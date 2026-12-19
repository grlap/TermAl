// The native producer, persistence images and runtime share a single queue.
// Keep the two writer acknowledgements under test control.
use super::*;

#[path = "native_wait_retirement.rs"]
mod retirement;
use crate::persist::PersistedState;
use crate::prompt_queue::wait_delivery::{TEST_REPORT_VISITS, TEST_WITHDRAWAL_VISITS};
use crate::session_waits::{
    PublishedSessionWaits, SessionWaitDeliveryState as Stage, SessionWaitMemberCondition,
    TEST_PENDING_VISITS, TEST_REPORT_COPIES, TEST_WAIT_COMPARISONS, TEST_WAIT_COPIED_VIEWS,
};
use crate::tests::session_stop_idle_wait::seeded_delegation_wait;
use crate::tests::session_waits::{
    drain_session_wait_deltas, make_bound_registration, make_local_run_label,
};

fn enqueue(f: &Fixture, wait_id: &str) -> String {
    let mut inner = f.state.inner.lock().unwrap();
    inner
        .delegation_waits
        .push(seeded_delegation_wait(wait_id, &f.session));
    let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
    f.state.commit_locked(&mut inner).unwrap();
    assert_eq!(refresh.dispatch_parents.len(), 1);
    refresh.dispatch_parents[0].1.clone()
}

fn image(f: &Fixture) -> PersistedState {
    PersistedState::from_inner(&f.state.inner.lock().unwrap())
}

fn nonce(f: &Fixture, id: &str) -> String {
    let inner = f.state.inner.lock().unwrap();
    inner.sessions[inner.find_session_index(&f.session).unwrap()].queued_prompt_durability_holds[id]
        .nonce
        .clone()
}

fn view(f: &Fixture, id: &str, expected: Stage) -> Value {
    let snapshot = f.state.snapshot();
    let wait = snapshot.session_waits[&f.session]
        .iter()
        .find(|w| w.resume.as_ref().is_some_and(|r| r.prompt_id == id))
        .expect("the original milestone is visible");
    assert_eq!(wait.delivery, expected);
    serde_json::to_value(wait.resume.as_ref().unwrap()).unwrap()
}

// Give each unrelated private payload a clone witness. Build the fixture
// before taking a cut or counting the selected operation.
pub(in crate::tests) fn seed_unknowns(
    inner: &mut StateInner,
    index: usize,
    session: &str,
    unknown: &[&str],
    copies: &Arc<std::sync::atomic::AtomicUsize>,
) {
    use crate::prompt_queue::wait_delivery;
    for label in unknown {
        let wait = seeded_delegation_wait(label, session);
        let id = wait_delivery::queue(
            inner,
            index,
            wait_delivery::Source::Delegation(&wait),
            label.to_string(),
        )
        .unwrap();
        let record = &mut inner.sessions[index];
        let queued = record.queued_prompts.pop_back().unwrap();
        assert_eq!(queued.pending_prompt.id, id);
        record.queued_prompt_durability_holds.remove(&id);
        let delivery = record.prompt_deliveries.get_mut(&id).unwrap();
        delivery.disposition = PromptDeliveryDisposition::Ambiguous;
        let resume = delivery.wait_resume.as_mut().unwrap();
        resume.awaiting_row = false;
        resume.copy_probe = Some(wait_delivery::ReceiptCopyProbe(copies.clone()));
        let key = resume.key.clone();
        wait_delivery::release_marker(inner, &key, &id);
    }
}

fn add_running_wait(f: &Fixture, inner: &mut StateInner) {
    let root = f._root.path();
    let dir = root.join(".git/review-runs/running");
    let registration = make_bound_registration("running", "request", &dir, &f.session, None);
    inner
        .test_run_registrations
        .insert("running".into(), registration);
    inner.test_runs.registered.insert("running".into());
    inner.test_run_waits.push(TestRunWaitRecord {
        id: "pending-test".into(),
        session_id: f.session.clone(),
        run_ids: vec!["running".into()],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: None,
        runs: vec![make_local_run_label(
            "running",
            &dir,
            root,
            &f.session,
            Some("request"),
            true,
            false,
        )],
    });
}

#[test]
fn mixed_remote_wait_matches_only_its_durable_pending_source_with_a_held_row() {
    use crate::prompt_queue::wait_delivery;
    use crate::test_run::{RemoteTestRunWaitLabel, TestRunWaitVerdict};
    let f = Fixture::new(test_app_state(), "mixed-poll");
    let (id, wait) = {
        let mut inner = f.state.inner.lock().unwrap();
        add_running_wait(&f, &mut inner);
        let index = inner.find_session_index(&f.session).unwrap();
        let host = crate::federation::registry::FederationHostIdentity {
            host_id: Uuid::new_v4().to_string(),
            host_generation: 1,
        };
        let reference = format!("host:{}::test-remote", host.host_id);
        let mut remote = make_local_run_label(
            &reference,
            f._root.path(),
            f._root.path(),
            &f.session,
            None,
            false,
            false,
        );
        remote.remote = Some(RemoteTestRunWaitLabel {
            host,
            project_id: "project".into(),
            creation_id: inner.sessions[index].federation_native_creation_id.clone(),
            project_scope: Some("project".into()),
            identity: None,
            facts: None,
            detail: "pending".into(),
            confirmed: false,
        });
        let wait = &mut inner.test_run_waits[0];
        wait.mode = DelegationWaitMode::Any;
        wait.run_ids.push(reference);
        wait.runs.push(remote);
        wait.runs[0].registration_progress.record_follow_up = true;
        let wait = wait.clone();
        let id = wait_delivery::queue(
            &mut inner,
            index,
            wait_delivery::Source::Verdicts(&wait, &[Some(TestRunWaitVerdict::Pass), None]),
            "local verdict".into(),
        )
        .unwrap();
        crate::persist::persist_state(f.state.persistence_path.as_path(), &inner).unwrap();
        (id, wait)
    };
    let mut changed = wait.clone();
    changed.title = Some("different".into());
    assert!(!f.state.test_remote_wait_durable(&changed));
    let active = f.state.test_remote_wait_durable(&wait);
    {
        let mut inner = f.state.inner.lock().unwrap();
        inner.test_run_waits.clear();
        crate::persist::persist_state(f.state.persistence_path.as_path(), &inner).unwrap();
    }
    assert!(
        !f.state.test_remote_wait_durable(&wait),
        "a consumed marker cannot authorize a poll"
    );
    assert_eq!(f.queue_ids(), [id.clone()]);
    assert_eq!(f.delivery(&id).unwrap().attempt, 0);
    assert_eq!(f.delivered_prompts(), 0);
    assert!(
        active,
        "an outstanding row must not block polling of the matching active source"
    );
}

#[test]
fn native_row_and_attempt_ack_touch_only_the_selected_receipt() {
    let measure =
        |unknown: &[&str]| [false, true].map(|pending| measure_wait_acks(unknown, pending));
    let baseline = measure(&[]);
    let unknown = ["older-a", "older-b"];
    let more = measure(&unknown);
    for ((work, output, _), (more_work, more_output, _)) in baseline.into_iter().zip(more) {
        assert_eq!(more_output, output.map(|n| n * (1 + unknown.len())));
        assert_eq!(work, more_work, "receipt work at [row, attempt] ACK");
    }
    assert_eq!(
        baseline.map(|(_, _, visits)| visits),
        more.map(|(_, _, visits)| visits),
        "pending predicate visits at [row, attempt] ACK without and with a running test"
    );
}

fn measure_wait_acks(unknown: &[&str], pending: bool) -> ([usize; 2], [usize; 2], [usize; 2]) {
    use crate::prompt_queue::{TEST_RECEIPT_WORK, TEST_WAIT_OUTPUT};
    use std::sync::atomic::AtomicUsize;
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let mailbox = Arc::new(StateBroadcastMailbox::default());
    state.state_broadcast_mailbox = Some(mailbox.clone());
    let other = test_session_id(&state, Agent::Codex);
    let f = Fixture::new(state, "measured-acks");
    let copies = Arc::new(AtomicUsize::new(0));
    {
        let mut inner = f.state.inner.lock().unwrap();
        let index = inner.find_session_index(&f.session).unwrap();
        seed_unknowns(&mut inner, index, &f.session, unknown, &copies);
        sync_pending_prompts(&mut inner.sessions[index]);
        let other_index = inner.find_session_index(&other).unwrap();
        seed_unknowns(
            &mut inner,
            other_index,
            &other,
            &["unrelated"],
            &Default::default(),
        );
        sync_pending_prompts(&mut inner.sessions[other_index]);
        if pending {
            add_running_wait(&f, &mut inner);
        }
        f.state.commit_locked(&mut inner).unwrap();
    }
    let streaming = "streaming-text";
    f.state
        .push_message(
            &other,
            Message::Text {
                id: streaming.into(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "stream".into(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            },
        )
        .unwrap();
    let id = enqueue(&f, "current");
    f.state.request_queued_prompt_durability(&f.session, &id);
    let row = writer.take(HeldFence::Durability);
    let row_nonce = nonce(&f, &id);
    {
        let inner = f.state.inner.lock().unwrap();
        let mut published = inner.published_session_waits.lock().unwrap();
        let report = &mut published.by_session.get_mut(&other).unwrap()[0];
        assert_eq!(report.delivery, Stage::Unknown);
        report.copy_probe.0 = true;
    }
    let capture = || {
        let inner = f.state.inner.lock().unwrap();
        f.state.publish_state_cut_locked(&inner);
        mailbox
            .take_pending_for_test()
            .into_iter()
            .rev()
            .find_map(|work| match work {
                StateBroadcastWork::ImmutableSnapshot(cut) => Some(cut),
                _ => None,
            })
            .expect("production mailbox received the immutable cut")
    };

    // Run the real callbacks on this thread while holding the writer.
    // Deliver the duplicate completions afterwards to exercise their fences.
    let measure = |ack: &dyn Fn()| {
        let before_ack = f.state.snapshot();
        TEST_REPORT_COPIES.set(0);
        let cut = capture();
        let capture_copies = TEST_REPORT_COPIES.replace(0);
        TEST_REPORT_VISITS.with(|visits| visits.borrow_mut().clear());
        f.state
            .append_text_delta(&other, streaming, " more")
            .unwrap();
        copies.store(0, Ordering::Relaxed);
        TEST_RECEIPT_WORK.with(|n| n.set(0));
        TEST_WAIT_OUTPUT.with(|n| n.set(0));
        TEST_PENDING_VISITS.set(0);
        TEST_WAIT_COMPARISONS.set(0);
        TEST_WAIT_COPIED_VIEWS.set(0);
        ack();
        TEST_REPORT_VISITS.with(|visits| {
            let visits = visits.borrow();
            assert_eq!(
                visits.get(&other),
                None,
                "a text delta must not reproject another owner's wait reports"
            );
            assert!(visits[&f.session] > 0);
        });
        let visits = TEST_PENDING_VISITS.get();
        let work = TEST_RECEIPT_WORK.with(|n| n.get());
        let output = TEST_WAIT_OUTPUT.with(|n| n.get());
        assert_eq!(copies.load(Ordering::Relaxed), 0);
        assert!(work > 0);
        assert!(output > 0);
        let ack_copies = TEST_REPORT_COPIES.replace(0);
        let latest = capture();
        let latest_copies = TEST_REPORT_COPIES.replace(0);
        let old = cut.materialize();
        let current = latest.materialize();
        let after_ack = f.state.snapshot();
        assert_eq!(old.session_waits_seq, before_ack.session_waits_seq);
        assert_eq!(old.session_waits, before_ack.session_waits);
        assert_eq!(current.session_waits_seq, after_ack.session_waits_seq);
        assert_eq!(current.session_waits, after_ack.session_waits);
        assert_eq!(current.session_waits[&other], old.session_waits[&other]);
        assert!(current.session_waits_seq > old.session_waits_seq);
        assert!(current.session_waits.ptr_eq(&after_ack.session_waits));
        assert!(old.session_waits.ptr_eq(&before_ack.session_waits));
        // Positive control for the copy witness, outside both capture windows.
        TEST_REPORT_COPIES.set(0);
        let _copy = current.session_waits[&other][0].clone();
        assert_eq!(TEST_REPORT_COPIES.get(), 1);
        assert!(old.revision < current.revision);
        let waits = &current.session_waits[&f.session];
        let selected = usize::from(pending);
        assert_eq!(waits.len(), selected + 1 + unknown.len());
        // Each publication compares one full result, but only a changed
        // result needs both a snapshot and an event.
        let publications = TEST_WAIT_COMPARISONS.get();
        let changes = (current.session_waits_seq - old.session_waits_seq) as usize;
        assert_eq!(output, publications * (1 + unknown.len()));
        assert_eq!(TEST_WAIT_COPIED_VIEWS.get(), changes * waits.len());
        if pending {
            assert_eq!(waits[0].wait_id, "pending-test");
            assert_eq!(
                waits[0].members[0].condition,
                SessionWaitMemberCondition::Outstanding
            );
        }
        let before = &old.session_waits[&f.session];
        assert_eq!(
            visits > 0,
            pending,
            "only a running test needs prior registrations"
        );
        assert_eq!(waits[..selected], before[..selected]);
        assert_eq!(waits[selected].wait_id, "current");
        assert_eq!(waits[selected + 1..], before[selected + 1..]);
        (
            work,
            output,
            visits,
            [capture_copies, ack_copies, latest_copies],
        )
    };
    let (row_work, row_output, row_visits, row_copies) = measure(&|| {
        f.state
            .settle_queued_prompt_durability(&f.session, &id, &row_nonce, Ok(()))
    });
    let attempt = writer.take(HeldFence::WriteAhead);
    view(&f, &id, Stage::Queued);
    assert_eq!(f.delivered_prompts(), 0);
    let write_ahead = f.delivery(&id).unwrap().write_ahead;
    let (attempt_work, attempt_output, attempt_visits, attempt_copies) = measure(&|| {
        f.state
            .settle_prompt_delivery_write_ahead(&f.session, &id, &write_ahead, Ok(()))
    });
    view(&f, &id, Stage::Unknown);
    let command = f.received_prompt("one native resume");
    assert_eq!(
        f.delivery(&id).unwrap().turn_generation,
        Some(command.turn_generation)
    );
    row.finish(Ok(()));
    attempt.finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    assert_eq!(f.delivered_prompts(), 0);
    assert_eq!(
        [row_copies, attempt_copies],
        [[0; 3]; 2],
        "unrelated report copies [capture, ACK, capture] across row and attempt"
    );
    // Removing the last report really does invalidate this owner's table.
    {
        let mut inner = f.state.inner.lock().unwrap();
        let record = inner.session_mut(&other).unwrap();
        let report_id = record.wait_prompt_ids.iter().next().unwrap().clone();
        record.prompt_deliveries.remove_mut(&report_id);
        sync_pending_prompts(record);
        f.state.commit_locked(&mut inner).unwrap();
    }
    assert!(!f.state.snapshot().session_waits.contains_key(&other));
    (
        [row_work, attempt_work],
        [row_output, attempt_output],
        [row_visits, attempt_visits],
    )
}

#[test]
fn selective_publication_keeps_pending_delegations_and_stops_at_the_first_report() {
    use crate::prompt_queue::TEST_WAIT_OUTPUT;
    let f = Fixture::new(test_app_state(), "selective-publication");
    let mut inner = f.state.inner.lock().unwrap();
    let index = inner.find_session_index(&f.session).unwrap();
    seed_unknowns(
        &mut inner,
        index,
        &f.session,
        &["older-a", "older-b"],
        &Default::default(),
    );
    sync_pending_prompts(&mut inner.sessions[index]);
    inner
        .delegation_waits
        .push(seeded_delegation_wait("pending-delegation", &f.session));
    add_running_wait(&f, &mut inner);
    // Start with the same projection used on reload, then recover only the run.
    let initial = PublishedSessionWaits::from_state_inner(&inner);
    let before = initial.by_session[&f.session].clone();
    assert_eq!(before[0].wait_id, "pending-delegation");
    assert_eq!(before[1].wait_id, "pending-test");
    assert_eq!(before.len(), 4);
    *inner.published_session_waits.lock().unwrap() = initial;
    inner.delegation_waits[0].title = Some("uncommitted".into());
    inner.test_run_waits[0].title = Some("recovered".into());
    let runs = ["running".to_owned()].into_iter().collect();
    let mut deltas = f.state.subscribe_delta_events();
    for changed in [true, false] {
        TEST_PENDING_VISITS.set(0);
        TEST_WAIT_OUTPUT.set(0);
        TEST_WAIT_COMPARISONS.set(0);
        TEST_WAIT_COPIED_VIEWS.set(0);
        f.state.publish_session_waits_for_runs_locked(&inner, &runs);
        let published = inner.published_session_waits.lock().unwrap();
        let waits = &published.by_session[&f.session];
        assert_eq!(waits[0], before[0]);
        assert_eq!(waits[1].title.as_deref(), Some("recovered"));
        assert_eq!(waits[2..], before[2..]);
        assert_eq!(published.seq, 1);
        assert_eq!(
            drain_session_wait_deltas(&mut deltas).len(),
            usize::from(changed)
        );
        assert_eq!(TEST_WAIT_OUTPUT.get(), 2);
        assert_eq!(TEST_WAIT_COMPARISONS.get(), 1);
        assert_eq!(
            TEST_WAIT_COPIED_VIEWS.get(),
            if changed { waits.len() } else { 0 }
        );
        // Both prior lookups may inspect two registrations and one boundary each.
        assert!(
            TEST_PENDING_VISITS.get() <= 6,
            "visits: {}",
            TEST_PENDING_VISITS.get()
        );
    }

    // One last full refresh drops the registrations but retains the reports.
    inner.delegation_waits.clear();
    inner.test_run_waits.clear();
    f.state
        .publish_session_waits_for_active_owners_locked(&inner);
    {
        let published = inner.published_session_waits.lock().unwrap();
        assert_eq!(published.by_session[&f.session], before[2..]);
        assert_eq!(published.seq, 2);
    }
    TEST_WAIT_OUTPUT.set(0);
    f.state
        .publish_session_waits_for_active_owners_locked(&inner);
    assert_eq!(
        TEST_WAIT_OUTPUT.get(),
        0,
        "a reports-only owner is no longer pending"
    );
    assert_eq!(drain_session_wait_deltas(&mut deltas).len(), 1);
}

#[test]
fn exact_runtime_exit_before_provider_enqueue_keeps_one_passive_native_head() {
    for acp in [false, true] {
        exit_before_enqueue(acp, false);
    }
}

#[test]
fn revoking_claude_mcp_before_provider_enqueue_keeps_one_passive_native_head() {
    exit_before_enqueue(false, true);
}

fn install_claude_descriptor(f: &Fixture) -> String {
    let root = f._root.path();
    let project = create_test_project(&f.state, root, "Claude descriptor revocation");
    crate::tests::engram_host_adapter::enable_test_project_engram(&f.state, &project, root);
    with_record(f, |record| {
        record.session.project_id = Some(project.clone())
    });
    f.state
        .engram_mcp_stdio_config_for_runtime(&f.session, &f.token)
        .expect("the selected Claude runtime has an installed descriptor");
    project
}

#[test]
fn revoking_claude_mcp_after_provider_enqueue_keeps_an_unconfirmed_wait_unknown() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "revocation-after-enqueue");
    let project = install_claude_descriptor(&f);
    let id = enqueue(&f, "unconfirmed-on-revocation");
    f.state.request_queued_prompt_durability(&f.session, &id);
    writer.take(HeldFence::Durability).finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let sent = f.received_prompt("provider enqueue before disable");
    assert!(sent.text.contains("unconfirmed-on-revocation"));
    f.state
        .update_project_engram_settings(&project, Default::default())
        .unwrap();
    f.state
        .handle_runtime_exit_if_matches(&f.session, &f.token, None)
        .unwrap();
    view(&f, &id, Stage::Unknown);
    assert_eq!(
        f.delivery(&id).unwrap().disposition,
        PromptDeliveryDisposition::Ambiguous
    );
    assert!(f.queue_ids().is_empty());
    assert_eq!(f.delivered_prompts(), 0);
}

fn exit_before_enqueue(acp: bool, revoke: bool) {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let mut f = Fixture::new(state, "exit-before-send");
    let acp_commands = acp.then(|| {
        let (handle, commands) = test_acp_runtime_handle(AcpAgent::Cursor, "exit-before-send");
        f.token = RuntimeToken::Acp(handle.runtime_id.clone());
        with_record(&f, |record| {
            record.runtime = SessionRuntime::Acp(handle);
            record.session.agent = Agent::Cursor;
            record.session.cursor_mode = Some(CursorMode::Agent);
            record.session.model = "auto".into();
            record.session.claude_approval_mode = None;
            record.session.claude_effort = None;
        });
        commands
    });
    let project = revoke.then(|| install_claude_descriptor(&f));
    let id = enqueue(&f, "unsent-on-exit");
    let later = f.enqueue_receipted("waiting successor");
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &nonce(&f, &id), Ok(()));
    let attempt = writer.take(HeldFence::WriteAhead);
    let proof = f.delivery(&id).unwrap().write_ahead;
    let (state, session, token) = (f.state.clone(), f.session.clone(), f.token.clone());
    crate::api::TEST_BEFORE_PROVIDER_SEND.set(Some(Box::new(move || {
        {
            let inner = state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
            assert!(record.native_wait_before_send(record.active_turn_generation));
        }
        if let Some(project) = project {
            state
                .update_project_engram_settings(&project, Default::default())
                .unwrap();
            let inner = state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
            assert!(matches!(record.runtime, SessionRuntime::None));
            assert!(record.engram_mcp_installed.is_none());
        }
        // After revocation this is a stale callback for the old runtime.
        state
            .handle_runtime_exit_if_matches(&session, &token, Some("exit before enqueue"))
            .unwrap();
    })));
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, &id, &proof, Ok(()));
    attempt.finish(Ok(()));
    let queue = f.queue_ids();
    assert_eq!(queue.len(), 2, "the unsent head must precede the successor");
    assert_eq!(queue[1], later);
    assert_ne!(queue[0], id);
    assert_eq!(
        f.delivery(&id).unwrap().disposition,
        PromptDeliveryDisposition::Rejected
    );
    writer.take(HeldFence::Durability).finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    assert_eq!(f.queue_ids(), queue);
    assert_eq!(f.delivery(&queue[0]).unwrap().attempt, 0);
    view(&f, &queue[0], Stage::Queued);
    assert_eq!(f.delivered_prompts(), 0);
    if let Some(commands) = acp_commands {
        assert!(
            !commands
                .try_iter()
                .any(|cmd| matches!(cmd, AcpRuntimeCommand::Prompt(_)))
        );
    }
}

#[test]
fn runtime_exit_settles_only_the_exact_live_attempt_among_unknown_waits() {
    use crate::prompt_queue::TEST_SETTLEMENT_VISITS;
    for (live, stale) in [(false, false), (true, false), (true, true)] {
        let mut state = test_app_state();
        let writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "exit-settlement");
        let handoff = |label: &str| {
            let id = enqueue(&f, label);
            f.state.request_queued_prompt_durability(&f.session, &id);
            writer.take(HeldFence::Durability).finish(Ok(()));
            writer.take(HeldFence::WriteAhead).finish(Ok(()));
            (id, f.received_prompt("wait handoff").turn_generation)
        };
        let history = ["old-a", "old-b"].map(|label| {
            let (id, turn) = handoff(label);
            f.state.note_prompt_delivery_outcome(
                &f.session,
                Some(turn),
                PromptDeliveryOutcome::Ambiguous("no confirmation".into()),
            );
            f.state
                .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
                .unwrap();
            id
        });
        let current = if live {
            let (id, _) = handoff("current");
            if stale {
                with_record(&f, |record| {
                    record.prompt_deliveries.get_mut(&id).unwrap().write_ahead =
                        "different attempt".into();
                });
            }
            Some(id)
        } else {
            assert!(matches!(
                f.state
                    .dispatch_turn(
                        &f.session,
                        SendMessageRequest {
                            text: "ordinary turn".into(),
                            expanded_text: None,
                            attachments: Vec::new(),
                            source_session_id: None,
                            source_mailbox: None,
                        }
                    )
                    .unwrap(),
                DispatchTurnResult::Dispatched(_)
            ));
            None
        };
        TEST_SETTLEMENT_VISITS.with(|count| count.set(0));
        f.state
            .handle_runtime_exit_if_matches(&f.session, &f.token, Some("runtime exited"))
            .unwrap();
        assert_eq!(
            TEST_SETTLEMENT_VISITS.with(|count| count.get()),
            usize::from(live)
        );
        for id in history {
            assert_eq!(
                f.delivery(&id).unwrap().disposition,
                PromptDeliveryDisposition::Ambiguous
            );
            view(&f, &id, Stage::Unknown);
        }
        if let Some(id) = current {
            assert_eq!(
                f.delivery(&id).unwrap().disposition,
                if stale {
                    PromptDeliveryDisposition::HandingOff
                } else {
                    PromptDeliveryDisposition::Ambiguous
                }
            );
        }
        assert_eq!(f.delivered_prompts(), 0);
    }
}

#[test]
fn restart_keeps_one_native_resume_whether_the_session_row_landed_or_was_deferred() {
    let f = Fixture::new(test_app_state(), "wait-marker");
    f.set_paused(true);
    let old = image(&f);
    let id = enqueue(&f, "missing-child");
    let complete = image(&f);
    let mut deferred = image(&f);
    deferred.sessions = old.sessions;
    for saved in [deferred, complete] {
        let bytes = serde_json::to_vec(&saved).unwrap();
        let mut inner = serde_json::from_slice::<PersistedState>(&bytes)
            .unwrap()
            .into_inner()
            .unwrap();
        crate::prompt_queue::wait_delivery::recover(&mut inner);
        let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
        assert!(record.orchestrator_auto_dispatch_blocked);
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.queued_prompts[0].pending_prompt.id, id);
        assert_eq!(
            record.prompt_deliveries[&id].disposition,
            PromptDeliveryDisposition::Pending
        );
        assert!(inner.delegation_waits.is_empty());
        assert_eq!(
            inner.published_session_waits.lock().unwrap().by_session[&f.session][0].delivery,
            Stage::Queued
        );
    }
}

#[test]
fn failed_row_then_attempt_require_fresh_proof_and_stop_invalidates_a_late_ack() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "wait-retry");
    let id = enqueue(&f, "failed-proof");
    let first = nonce(&f, &id);
    f.state.settle_queued_prompt_durability(
        &f.session,
        &id,
        &first,
        Err(PersistFenceError::Deadline),
    );
    assert!(
        view(&f, &id, Stage::Queued)["reason"]
            .as_str()
            .unwrap()
            .contains("Deadline")
    );
    f.state.resume_session_queue(&f.session).unwrap();
    let row = writer.take(HeldFence::Durability);
    assert_ne!(nonce(&f, &id), first);
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &first, Ok(()));
    assert_eq!(f.delivery(&id).unwrap().attempt, 0);
    row.finish(Ok(()));
    let attempt = writer.take(HeldFence::WriteAhead);
    let old = f.delivery(&id).unwrap().write_ahead;
    f.state.settle_prompt_delivery_write_ahead(
        &f.session,
        &id,
        &old,
        Err(PersistFenceError::Deadline),
    );
    assert!(
        view(&f, &id, Stage::Queued)["reason"]
            .as_str()
            .unwrap()
            .contains("Deadline")
    );
    assert!(
        f.state
            .dispatch_next_queued_turn(&f.session, false)
            .unwrap()
            .is_none()
    );
    let retry = writer.take(HeldFence::WriteAhead);
    let current = f.delivery(&id).unwrap().write_ahead;
    assert_ne!(current, old);
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, &id, &old, Ok(()));
    assert!(
        f.state
            .stop_idle_waiting_session(&f.session)
            .unwrap()
            .is_some()
    );
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, &id, &current, Ok(()));
    attempt.finish(Ok(()));
    retry.finish(Ok(()));
    view(&f, &id, Stage::Stopped);
    assert!(f.queue_ids().is_empty());
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn boot_refusal_has_one_replacement_even_when_the_original_receipt_is_evicted() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "boot-refusal");
    // Use the boot launcher's ACP override for the closed provider channel.
    with_record(&f, |record| {
        record.runtime = SessionRuntime::None;
        record.session.agent = Agent::Cursor;
        record.session.cursor_mode = Some(CursorMode::Agent);
        record.session.model = "auto".into();
        record.session.claude_approval_mode = None;
        record.session.claude_effort = None;
    });
    let id = enqueue(&f, "boot-native");
    let successor = enqueue_successor(&f, "later");
    // The original becomes the oldest settled entry at refusal.
    with_record(&f, |record| {
        let mut settled = record.prompt_deliveries[&id].clone();
        settled.wait_resume = None;
        settled.entry = None;
        settled.disposition = PromptDeliveryDisposition::Accepted;
        for n in 0..crate::prompt_queue::PROMPT_DELIVERY_SETTLED_LIMIT {
            settled.sequence += 1;
            record
                .prompt_deliveries
                .insert_mut(format!("newer-{n}"), settled.clone());
        }
        sync_pending_prompts(record);
    });
    let mut saved = image(&f).into_inner().unwrap();
    crate::prompt_queue::wait_delivery::recover(&mut saved);
    *f.state.inner.lock().unwrap() = saved;
    f.state.resume_ready_named_root_continuations_after_boot();

    // A separate activation starts the write. Split the acknowledgement
    // from its drain so the post-listen Workflow pass can win promotion.
    assert!(
        f.state
            .dispatch_next_queued_turn_with_prompt(&f.session, false)
            .unwrap()
            .is_none()
    );
    let ack = writer.take(HeldFence::WriteAhead);
    let proof = with_record(&f, |record| {
        let receipt = record.prompt_deliveries.get_mut(&id).unwrap();
        receipt.write_ahead_acknowledged = true;
        receipt.write_ahead.clone()
    });
    let (runtime, receiver) = test_acp_runtime_handle(AcpAgent::Cursor, "boot-refusal");
    drop(receiver);
    f.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
    f.state.dispatch_orphaned_workflow_prompts();
    assert!(!f.state.has_test_acp_runtime_override(AcpAgent::Cursor));
    assert!(f.delivery(&id).is_none(), "the settled receipt was evicted");
    f.state
        .dispatch_after_write_ahead(&f.session, &id, &proof, None);
    ack.finish(Ok(()));
    let queue = f.queue_ids();
    assert_eq!(queue.len(), 2, "exactly one replacement and the successor");
    assert_eq!(queue[1], successor);
    let replacement = &queue[0];
    assert!(f.delivery(replacement).unwrap().wait_resume.is_some());
    writer.take(HeldFence::Durability).finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    view(&f, replacement, Stage::Queued);
    assert_eq!(f.delivery(replacement).unwrap().attempt, 0);
    assert_eq!(f.queue_ids(), queue);
}

#[test]
fn shutdown_before_native_handoff_keeps_the_boot_attempt_ahead_of_its_successor() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "shutdown-wait");
    let id = enqueue(&f, "before-shutdown");
    let successor = enqueue_successor(&f, "after the wait");
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &nonce(&f, &id), Ok(()));
    let original = writer.take(HeldFence::WriteAhead);
    // Split promotion from the runtime handoff at the same boundary as the
    // shutdown check. Keep the writer's duplicate completion under control.
    let old = with_record(&f, |record| {
        let delivery = record.prompt_deliveries.get_mut(&id).unwrap();
        delivery.write_ahead_acknowledged = true;
        delivery.write_ahead.clone()
    });
    let started = f
        .state
        .dispatch_next_queued_turn_with_prompt(&f.session, false)
        .unwrap()
        .unwrap();
    assert_eq!(started.queued.pending_prompt.id, id);
    f.state.trigger_shutdown_signal();
    assert!(matches!(
        f.state.deliver_queued_turn_dispatch(started),
        TurnDispatchDeliveryOutcome::Held { .. }
    ));
    original.finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    assert_eq!(f.delivered_prompts(), 0);
    let bytes = serde_json::to_vec(&image(&f)).unwrap();

    for case in ["deliver", "pause", "new-hold", "stop", "crash"] {
        let mut state = test_app_state();
        let boot_writer = DeliveryWriter::attach(&mut state);
        let mut restored = serde_json::from_slice::<PersistedState>(&bytes)
            .unwrap()
            .into_inner()
            .unwrap();
        crate::prompt_queue::wait_delivery::recover(&mut restored);
        let record = &restored.sessions[restored.find_session_index(&f.session).unwrap()];
        let head = &record.queued_prompts[0];
        assert_eq!(head.pending_prompt.id, id);
        assert!(head.promoted_message_index.is_some());
        assert!(record.queued_prompt_durability_holds[&id].acknowledged);
        assert_eq!(
            record.prompt_deliveries[&id].disposition,
            PromptDeliveryDisposition::Pending
        );
        *state.inner.lock().unwrap() = restored;
        state.resume_ready_named_root_continuations_after_boot();
        state.request_recovered_wait_rows();
        state.dispatch_orphaned_workflow_prompts();
        let proof = boot_writer.take(HeldFence::WriteAhead);
        let (token, runtime_input, prompts) =
            install_test_claude_runtime(&state, &f.session, "boot-native");
        let restarted = Fixture {
            state,
            session: f.session.clone(),
            token,
            runtime_input,
            prompts,
            _root: TestTempRoot::create(&format!("shutdown-boot-{case}")),
        };
        let attempt = restarted.delivery(&id).unwrap();
        assert_eq!(attempt.disposition, PromptDeliveryDisposition::HandingOff);
        assert!(attempt.resume.is_none());
        assert_ne!(attempt.write_ahead, old);
        let acknowledge = |nonce: &str| {
            restarted.state.settle_prompt_delivery_write_ahead(
                &restarted.session,
                &id,
                nonce,
                Ok(()),
            )
        };
        acknowledge(&old);
        assert_eq!(restarted.delivered_prompts(), 0);
        assert_eq!(restarted.queue_ids(), [id.clone(), successor.clone()]);
        match case {
            "pause" => {
                restarted.set_paused(true);
                restarted.set_paused(false);
                // The invalid attempt still bars its successor until settlement.
                assert!(
                    restarted
                        .state
                        .dispatch_next_queued_turn_with_prompt(&restarted.session, false)
                        .unwrap()
                        .is_none()
                );
            }
            "new-hold" => {
                with_record(&restarted, |record| {
                    record
                        .queued_prompt_durability_holds
                        .get_mut(&id)
                        .unwrap()
                        .nonce = Uuid::new_v4().to_string();
                });
            }
            "stop" => {
                assert!(
                    restarted
                        .state
                        .stop_idle_waiting_session(&restarted.session)
                        .unwrap()
                        .is_some()
                );
            }
            "crash" => {
                let mut crash = serde_json::from_slice::<PersistedState>(
                    &serde_json::to_vec(&image(&restarted)).unwrap(),
                )
                .unwrap()
                .into_inner()
                .unwrap();
                crate::prompt_queue::wait_delivery::recover(&mut crash);
                let record = &crash.sessions[crash.find_session_index(&restarted.session).unwrap()];
                assert_eq!(
                    record.prompt_deliveries[&id].disposition,
                    PromptDeliveryDisposition::Ambiguous
                );
                assert!(
                    !record
                        .queued_prompts
                        .iter()
                        .any(|q| q.pending_prompt.id == id)
                );
                assert_eq!(
                    crash.published_session_waits.lock().unwrap().by_session[&restarted.session][0]
                        .delivery,
                    Stage::Unknown
                );
                proof.finish(Err(PersistFenceError::Deadline));
                restarted.state.persist_settlement_lifetime.stop_and_join();
                continue;
            }
            _ => {}
        }
        acknowledge(&attempt.write_ahead);
        if case == "deliver" {
            assert_eq!(
                restarted.queue_ids(),
                vec![successor.clone()],
                "only the restored head was promoted"
            );
            let command = restarted.received_prompt("boot delivered the restored report");
            assert!(command.text.contains("before-shutdown"));
            assert_eq!(
                restarted.delivery(&id).unwrap().turn_generation,
                Some(command.turn_generation)
            );
        } else if matches!(case, "pause" | "new-hold") {
            assert_eq!(restarted.queue_ids(), [id.clone(), successor.clone()]);
            assert_eq!(
                restarted.delivery(&id).unwrap().disposition,
                PromptDeliveryDisposition::Pending
            );
        } else {
            assert_eq!(restarted.queue_ids(), [successor.clone()]);
            view(&restarted, &id, Stage::Stopped);
        }
        proof.finish(Ok(()));
        restarted.state.persist_settlement_lifetime.stop_and_join();
        assert_eq!(restarted.delivered_prompts(), 0);
    }
}

#[test]
fn only_runtime_acceptance_identifies_the_actual_wait_turn() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "wait-start");
    let id = enqueue(&f, "start");
    f.state.request_queued_prompt_durability(&f.session, &id);
    writer.take(HeldFence::Durability).finish(Ok(()));
    let attempt = writer.take(HeldFence::WriteAhead);
    view(&f, &id, Stage::Queued);
    let crash = image(&f).into_inner().unwrap();
    let record = &crash.sessions[crash.find_session_index(&f.session).unwrap()];
    assert!(record.queued_prompts.is_empty());
    assert_eq!(
        crash.published_session_waits.lock().unwrap().by_session[&f.session][0].delivery,
        Stage::Unknown
    );
    assert_eq!(f.delivered_prompts(), 0);
    attempt.finish(Ok(()));
    let command = f.received_prompt("wait prompt");
    let generation = command.turn_generation;
    let uuid = command.replay_generation.clone();
    let context = f.claude_context();
    assert!(apply_claude_writer_command(
        &context,
        &mut Vec::new(),
        ClaudeRuntimeCommand::Prompt(command)
    ));
    let unconfirmed = view(&f, &id, Stage::Unknown);
    assert!(unconfirmed.get("messageId").is_none());
    assert!(unconfirmed.get("turnGeneration").is_none());
    let mut frames = ClaudeReaderFrames::new(&context, f.runtime_input.clone(), None);
    let mut recorder = SessionRecorder::new(f.state.clone(), f.session.clone());
    let _ = apply_claude_frame(
        &context,
        &mut frames,
        &mut recorder,
        &json!({"type":"command_lifecycle","command_uuid":uuid,"state":"started"}),
    );
    let receipt = view(&f, &id, Stage::Started);
    assert_eq!(receipt["turnGeneration"], generation);
    assert_eq!(
        receipt["messageId"],
        f.delivery(&id).unwrap().message_id.unwrap()
    );
    let restored = image(&f).into_inner().unwrap();
    assert_eq!(
        restored.published_session_waits.lock().unwrap().by_session[&f.session][0].delivery,
        Stage::Started
    );
    assert!(
        restored.sessions[restored.find_session_index(&f.session).unwrap()]
            .queued_prompts
            .is_empty()
    );
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn rejection_requeues_only_the_matching_wait_under_a_new_id_ahead_of_its_neighbor() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "wait-refusal");
    let id = enqueue(&f, "first");
    let neighbor = enqueue(&f, "second");
    f.state.request_queued_prompt_durability(&f.session, &id);
    writer.take(HeldFence::Durability).finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let command = f.received_prompt("first wait");
    let generation = Some(command.turn_generation);
    // A durable refusal followed by a crash before requeue is retryable.
    // A crash before the refusal itself would be unknown.
    let mut saved = image(&f);
    let row = saved
        .sessions
        .iter_mut()
        .find(|s| s.session.id == f.session)
        .unwrap();
    let receipt = row.prompt_deliveries.get_mut(&id).unwrap();
    assert_eq!(receipt.disposition, PromptDeliveryDisposition::HandingOff);
    receipt.disposition = PromptDeliveryDisposition::Rejected;
    receipt.reason = Some("runtime unavailable".into());
    let mut recovered = test_app_state();
    let recovered_writer = DeliveryWriter::attach(&mut recovered);
    *recovered.inner.lock().unwrap() = saved.into_inner().unwrap();
    recovered.request_recovered_wait_rows();
    let recovered_row = recovered_writer.take(HeldFence::Durability);
    recovered.request_recovered_wait_rows();
    {
        let inner = recovered.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
        assert_eq!(record.queued_prompts.len(), 2);
        let replacement = &record.queued_prompts[0].pending_prompt.id;
        assert_ne!(replacement, &id);
        assert!(record.prompt_deliveries[replacement].wait_resume.is_some());
        assert_eq!(record.queued_prompts[1].pending_prompt.id, neighbor);
    }
    recovered_row.finish(Ok(()));
    f.state.note_prompt_delivery_outcome(
        &f.session,
        generation,
        PromptDeliveryOutcome::Rejected("runtime unavailable".into()),
    );
    let replacement = writer.take(HeldFence::Durability);
    let queue = f.queue_ids();
    assert_eq!(queue.len(), 2);
    assert_ne!(queue[0], id);
    assert_eq!(queue[1], neighbor);
    let snapshot = f.state.snapshot();
    let views = &snapshot.session_waits[&f.session];
    assert_eq!(views.len(), 2);
    for (prompt_id, wait_id) in queue.iter().zip(["first", "second"]) {
        let wait = views.iter().find(|v| v.wait_id == wait_id).unwrap();
        assert_eq!(&wait.resume.as_ref().unwrap().prompt_id, prompt_id);
        assert_eq!(wait.delivery, Stage::Queued);
    }
    f.state.note_prompt_delivery_outcome(
        &f.session,
        generation,
        PromptDeliveryOutcome::Rejected("repeated rejection".into()),
    );
    assert_eq!(f.queue_ids(), queue);
    assert_eq!(f.delivered_prompts(), 0);
    replacement.finish(Ok(()));
}

#[test]
fn writer_confirms_wait_withdrawal_before_an_ordinary_restart() {
    for cancel in [false, true] {
        let host = DurableHost::new();
        let f = Fixture::new(host.boot(), "withdrawal");
        let id = enqueue(&f, "original");
        if cancel {
            f.state.cancel_queued_prompt(&f.session, &id).unwrap();
        } else {
            f.state
                .stop_idle_waiting_session(&f.session)
                .unwrap()
                .unwrap();
        }
        // Read the SQLite image before shutdown can flush anything else.
        let restored = load_state(f.state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        let record = &restored.sessions[restored.find_session_index(&f.session).unwrap()];
        assert_eq!(record.orchestrator_auto_dispatch_blocked, !cancel);
        assert!(record.queued_prompts.is_empty());
        assert!(restored.delegation_waits.is_empty());
        let restarted = host.restart(f);
        view(&restarted, &id, Stage::Stopped);
        assert!(restarted.queue_ids().is_empty());
        assert_eq!(restarted.delivered_prompts(), 0);
        restarted.state.shutdown_persist_blocking();
        host.finish(restarted);
    }
}

#[test]
fn cancel_during_the_queue_write_retires_the_marker_and_ignores_a_late_ack() {
    for child in [false, true] {
        assert_eq!(
            cancel_work(&[], child),
            cancel_work(&["unknown-one", "unknown-two"], child),
            "receipt work on Cancel (paused child = {child})"
        );
    }
}

fn cancel_work(unknown: &[&str], child: bool) -> usize {
    use crate::prompt_queue::{TEST_RECEIPT_WORK, TEST_WAIT_OUTPUT};
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "wait-cancel");
    {
        let mut inner = f.state.inner.lock().unwrap();
        let index = inner.find_session_index(&f.session).unwrap();
        seed_unknowns(&mut inner, index, &f.session, unknown, &Default::default());
        sync_pending_prompts(&mut inner.sessions[index]);
        f.state.commit_locked(&mut inner).unwrap();
    }
    let id = enqueue(&f, "cancel-me");
    if child {
        retirement::install_outer(&f);
        f.set_paused(true);
    }
    f.state.request_queued_prompt_durability(&f.session, &id);
    let row = writer.take(HeldFence::Durability);
    let mut old_marker = image(&f);
    TEST_RECEIPT_WORK.set(0);
    TEST_WAIT_OUTPUT.set(0);
    f.state.cancel_queued_prompt(&f.session, &id).unwrap();
    let visits = TEST_RECEIPT_WORK.get();
    assert_eq!(TEST_WAIT_OUTPUT.get(), 1 + unknown.len());
    with_record(&f, |r| {
        assert!(r.session.pending_prompts.is_empty());
        assert!(!r.queued_prompt_durability_holds.contains_key(&id));
        assert!(
            r.session
                .prompt_deliveries
                .iter()
                .any(|d| d.prompt_id == id)
        );
    });
    row.finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    let saved = image(&f);
    assert!(saved.delegation_waits.is_empty());
    old_marker.sessions = saved.sessions;
    let restored = old_marker.into_inner().unwrap();
    let parent = &restored.sessions[restored.find_session_index(&f.session).unwrap()];
    assert!(parent.queued_prompts.is_empty());
    assert!(restored.wait_rows.delegations.is_empty());
    view(&f, &id, Stage::Stopped);
    assert_eq!(f.delivered_prompts(), 0);
    visits
}

#[test]
fn stop_of_a_deferred_native_dispatch_does_not_requeue_the_refusal_on_boot() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "wait-promoted-stop");
    let id = enqueue(&f, "promoted");
    let generation = with_record(&f, |record| {
        let row = record.queued_prompts.pop_front().unwrap();
        record.session.status = SessionStatus::Active;
        record.active_turn_generation += 1;
        let generation = record.active_turn_generation;
        let receipt = record.prompt_deliveries.get_mut(&id).unwrap();
        receipt.turn_generation = Some(generation);
        receipt.entry = Some(row);
        receipt.disposition = PromptDeliveryDisposition::HandingOff;
        record.track_promoted_prompt(&id);
        generation
    });
    let carrier = deferred_hand_off(&f, generation, "not yet sent");
    defer(&f, generation, &carrier);
    f.state.stop_session(&f.session).unwrap();
    view(&f, &id, Stage::Stopped);
    let mut restarted = test_app_state();
    let _restart_writer = DeliveryWriter::attach(&mut restarted);
    *restarted.inner.lock().unwrap() = image(&f).into_inner().unwrap();
    restarted.request_recovered_wait_rows();
    let inner = restarted.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
    assert!(record.queued_prompts.is_empty());
    assert!(record.prompt_deliveries[&id].entry.is_none());
    assert_eq!(f.delivered_prompts(), 0);
    drop(writer);
}

#[test]
fn non_pausing_runtime_reset_does_not_lose_a_later_wait_ack() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "wait-reset");
    let id = enqueue(&f, "reset");
    f.state.request_queued_prompt_durability(&f.session, &id);
    let row = writer.take(HeldFence::Durability);
    with_record(&f, |record| {
        record.claim_runtime_stop(
            crate::state::RuntimeStopOwnerKind::EngramMcpRevocation,
            f.token.clone(),
        );
        record.clear_runtime_stop();
    });
    assert!(
        f.state
            .dispatch_next_queued_turn(&f.session, false)
            .unwrap()
            .is_none()
    );
    row.finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let _command = f.received_prompt("wait after revocation");
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn producer_commit_failure_leaves_a_retryable_head_without_a_fence_request() {
    let mut f = Fixture::new(test_app_state(), "wait-commit-error");
    f.state.shutdown_persist_blocking();
    let original = f.state.persistence_path.clone();
    f.state.persistence_path = Arc::new(f._root.path().to_path_buf());
    let id = {
        let mut inner = f.state.inner.lock().unwrap();
        inner
            .delegation_waits
            .push(seeded_delegation_wait("commit-error", &f.session));
        let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
        assert!(f.state.commit_locked(&mut inner).is_err());
        refresh.dispatch_parents[0].1.clone()
    };
    assert!(
        view(&f, &id, Stage::Queued)["reason"]
            .as_str()
            .unwrap()
            .contains("commit failed")
    );
    let first = nonce(&f, &id);
    f.state.persistence_path = original;
    let writer = DeliveryWriter::attach(&mut f.state);
    f.state.resume_session_queue(&f.session).unwrap();
    let retry = writer.take(HeldFence::Durability);
    assert_ne!(nonce(&f, &id), first);
    retry.finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let _command = f.received_prompt("retried after failed commit");
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn only_an_independent_drain_can_activate_a_wait_queued_without_a_producer_wake() {
    for finish_turn in [true, false] {
        let mut state = test_app_state();
        let writer = DeliveryWriter::attach(&mut state);
        let mut f = Fixture::new(state, "producer-wake");
        let user = if finish_turn {
            hand_off_through_held_fences(&f, &writer, "earlier active turn");
            let turn = f.received_prompt("ordinary turn").turn_generation;
            f.state.note_prompt_delivery_outcome(
                &f.session,
                Some(turn),
                PromptDeliveryOutcome::Accepted,
            );
            None
        } else {
            let user = enqueue_successor(&f, "dormant user");
            let restored = image(&f).into_inner().unwrap();
            *f.state.inner.lock().unwrap() = restored;
            // Finish the boot predecessor phase before a new producer runs.
            f.state.resume_ready_named_root_continuations_after_boot();
            f.state.dispatch_orphaned_workflow_prompts();
            assert_eq!(f.queue_ids(), [user.clone()]);
            (f.token, f.runtime_input, f.prompts) =
                install_test_claude_runtime(&f.state, &f.session, "dormant");
            Some(user)
        };
        let id = enqueue(&f, "behind");
        f.state.request_queued_prompt_durability(&f.session, &id);
        let row = writer.take(HeldFence::Durability);
        let proof = nonce(&f, &id);
        if let Some(user) = user {
            f.state.cancel_queued_prompt(&f.session, &user).unwrap();
        } else {
            f.state
                .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
                .unwrap();
        }
        assert_eq!(f.delivery(&id).unwrap().attempt, 0);
        assert_eq!(f.queue_ids(), [id.clone()]);
        f.state
            .settle_queued_prompt_durability(&f.session, &id, &proof, Ok(()));
        assert_eq!(
            f.delivery(&id).unwrap().attempt,
            u32::from(finish_turn),
            "only turn completion supplied a drain"
        );
        row.finish(Ok(()));
        if finish_turn {
            writer.take(HeldFence::WriteAhead).finish(Ok(()));
            assert!(
                f.received_prompt("one report after turn completion")
                    .text
                    .contains("behind")
            );
        } else {
            view(&f, &id, Stage::Queued);
            assert_eq!(f.queue_ids(), [id]);
        }
        f.state.persist_settlement_lifetime.stop_and_join();
        assert_eq!(f.delivered_prompts(), 0);
    }
}

#[test]
fn session_and_workflow_stop_select_unsent_rows_without_visiting_unknown_history() {
    use crate::prompt_queue::{TEST_RECEIPT_WORK, TEST_WAIT_OUTPUT};
    let measure = |workflow: bool, reload: bool, active: bool, unknown: &[&str]| {
        let mut state = test_app_state();
        let writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "stop-selection");
        {
            let mut inner = f.state.inner.lock().unwrap();
            let index = inner.find_session_index(&f.session).unwrap();
            seed_unknowns(&mut inner, index, &f.session, unknown, &Default::default());
            sync_pending_prompts(&mut inner.sessions[index]);
            f.state.commit_locked(&mut inner).unwrap();
        }
        let active_prompt = active.then(|| {
            let prompt = hand_off_through_held_fences(&f, &writer, "running Workflow turn");
            f.received_prompt("the running member");
            prompt
        });
        let id = enqueue(&f, "withdraw");
        f.state.request_queued_prompt_durability(&f.session, &id);
        let row = writer.take(HeldFence::Durability);
        if reload {
            let mut saved = image(&f).into_inner().unwrap();
            crate::prompt_queue::wait_delivery::recover(&mut saved);
            *f.state.inner.lock().unwrap() = saved;
        }
        let neighbor = workflow.then(|| {
            install_workflow(&f);
            f.enqueue_receipted("ordinary Workflow continuation")
        });
        TEST_WITHDRAWAL_VISITS.set(0);
        TEST_RECEIPT_WORK.set(0);
        TEST_WAIT_OUTPUT.set(0);
        let stopped = if workflow {
            f.state.stop_orchestrator_instance("workflow").unwrap()
        } else {
            f.state
                .stop_idle_waiting_session(&f.session)
                .unwrap()
                .unwrap()
        };
        let visits = (TEST_WITHDRAWAL_VISITS.get(), TEST_RECEIPT_WORK.get());
        assert_eq!(TEST_WAIT_OUTPUT.get(), 1 + unknown.len());
        if let Some(neighbor) = neighbor {
            assert!(f.delivery(&neighbor).is_none());
            with_record(&f, |record| {
                assert!(
                    !record
                        .session
                        .prompt_deliveries
                        .iter()
                        .any(|view| view.prompt_id == neighbor)
                );
                assert!(
                    !record
                        .queued_prompt_durability_holds
                        .contains_key(&neighbor)
                );
            });
        }
        if let Some(active_prompt) = active_prompt {
            assert_eq!(
                f.delivery(&active_prompt).unwrap().disposition,
                PromptDeliveryDisposition::Ambiguous
            );
        }
        let reports = &stopped.session_waits[&f.session];
        assert_eq!(reports.len(), 1 + unknown.len());
        assert_eq!(reports[0].delivery, Stage::Stopped);
        assert!(reports[1..].iter().all(|r| r.delivery == Stage::Unknown));
        assert!(f.queue_ids().is_empty());
        row.finish(Ok(()));
        f.state.persist_settlement_lifetime.stop_and_join();
        assert_eq!(f.delivered_prompts(), 0);
        visits
    };
    let cases = |unknown: &[&str]| {
        (
            [false, true].map(|workflow| {
                [false, true].map(|reload| measure(workflow, reload, false, unknown))
            }),
            measure(true, false, true, unknown),
        )
    };
    let baseline = cases(&[]);
    assert_eq!(
        baseline,
        cases(&["unknown-a", "unknown-b"]),
        "Stop visits and receipt work for idle, reloaded and running members"
    );
}

#[test]
fn ordinary_failure_before_the_wait_write_keeps_the_only_wake() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "failure-before-row");
    hand_off_through_held_fences(&f, &writer, "earlier ordinary turn");
    let turn = f.received_prompt("ordinary turn").turn_generation;
    f.state
        .note_prompt_delivery_outcome(&f.session, Some(turn), PromptDeliveryOutcome::Accepted);
    let id = enqueue(&f, "late");
    f.state.request_queued_prompt_durability(&f.session, &id);
    let row = writer.take(HeldFence::Durability);
    assert!(
        f.state
            .fail_turn_if_runtime_matches_or_missing(&f.session, &f.token, turn, "failed turn")
            .unwrap()
    );
    assert_eq!(f.delivered_prompts(), 0);
    row.finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    assert!(
        f.received_prompt("wait after failure")
            .text
            .contains("late")
    );
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn refusal_cannot_drain_its_own_durable_replacement() {
    for cleanup in ["codex", "acp", "exit"] {
        refusal_with_durable_replacement(cleanup);
    }
}

fn refusal_with_durable_replacement(cleanup: &str) {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "refusal-drain");
    let id = enqueue(&f, "refused");
    f.state.request_queued_prompt_durability(&f.session, &id);
    writer.take(HeldFence::Durability).finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let turn = f.received_prompt("initial handoff").turn_generation;
    let (tx, rx) = mpsc::channel();
    crate::prompt_queue::TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move |phase| {
            if phase == "released" {
                tx.send(()).unwrap();
            }
        }))
    });
    // Force the replacement's ACK between the provider refusal and
    // the actual retained-turn failure or runtime-exit callback.
    f.state.note_prompt_delivery_outcome(
        &f.session,
        Some(turn),
        PromptDeliveryOutcome::Rejected("refused".into()),
    );
    writer.take(HeldFence::Durability).finish(Ok(()));
    phase_sync::receive(&rx, "replacement ACK before refusal cleanup");
    let replacement = f.queue_ids()[0].clone();
    assert_ne!(replacement, id);
    match cleanup {
        "codex" => assert!(
            f.state
                .fail_turn_if_runtime_matches_or_missing(&f.session, &f.token, turn, "refused")
                .unwrap()
        ),
        "acp" => f
            .state
            .fail_turn_if_runtime_matches(&f.session, &f.token, "refused")
            .unwrap(),
        "exit" => f
            .state
            .handle_runtime_exit_if_matches(&f.session, &f.token, Some("refused"))
            .unwrap(),
        _ => unreachable!(),
    }
    assert_eq!(
        f.delivery(&replacement).unwrap().disposition,
        PromptDeliveryDisposition::Pending
    );
    assert_eq!(f.delivered_prompts(), 0);
    if cleanup == "exit" {
        // This runtime has exited. Do not spawn a real provider.
        return;
    }
    if cleanup == "acp" {
        assert!(
            f.state
                .dispatch_next_queued_turn(&f.session, false)
                .unwrap()
                .is_none()
        );
    } else {
        f.state.resume_session_queue(&f.session).unwrap();
    }
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    assert!(
        f.received_prompt("independent retry")
            .text
            .contains("refused")
    );
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn workflow_clear_during_the_wait_write_cannot_revive_the_prompt() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "workflow-clear");
    let id = enqueue(&f, "clear-me");
    f.state.request_queued_prompt_durability(&f.session, &id);
    let row = writer.take(HeldFence::Durability);
    let mut absent = image(&f);
    absent.sessions.retain(|s| s.session.id != f.session);
    let restored = absent.into_inner().unwrap();
    assert!(
        PersistedState::from_inner(&restored)
            .delegation_waits
            .is_empty()
    );
    install_workflow(&f);
    let mut deltas = f.state.subscribe_delta_events();
    let stopped = f.state.stop_orchestrator_instance("workflow").unwrap();
    let views = &stopped.session_waits[&f.session];
    assert_eq!(views[0].delivery, Stage::Stopped);
    assert_eq!(views[0].resume.as_ref().unwrap().prompt_id, id);
    let mut updates = Vec::new();
    while let Ok(payload) = deltas.try_recv() {
        if let DeltaEvent::SessionWaitsUpdated {
            revision,
            session_id,
            waits,
            ..
        } = serde_json::from_str(&payload).unwrap()
            && session_id == f.session
        {
            updates.push((revision, waits));
        }
    }
    assert_eq!(updates, vec![(stopped.revision, views.clone())]);
    row.finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    let saved = image(&f);
    assert!(saved.delegation_waits.is_empty());
    let restored = saved.into_inner().unwrap();
    let record = &restored.sessions[restored.find_session_index(&f.session).unwrap()];
    assert!(record.queued_prompts.is_empty());
    assert_eq!(
        restored.published_session_waits.lock().unwrap().by_session[&f.session][0].delivery,
        Stage::Stopped
    );
    assert_eq!(f.delivered_prompts(), 0);
}

async fn public_stop(f: &Fixture) -> StatusCode {
    let (status, _): (StatusCode, Value) = request_json(
        &app_router(f.state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{}/stop", f.session))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    status
}

#[tokio::test]
async fn error_stop_requires_an_unsent_wait_and_preserves_cleanup_ownership() {
    let f = Fixture::new(test_app_state(), "error-stop-unknown");
    {
        let mut inner = f.state.inner.lock().unwrap();
        let index = inner.find_session_index(&f.session).unwrap();
        seed_unknowns(
            &mut inner,
            index,
            &f.session,
            &["unknown"],
            &Default::default(),
        );
        let record = &mut inner.sessions[index];
        record.session.status = SessionStatus::Error;
        sync_pending_prompts(record);
        f.state.commit_locked(&mut inner).unwrap();
    }
    assert_eq!(public_stop(&f).await, StatusCode::CONFLICT);
    let id = enqueue(&f, "cleanup");
    with_record(&f, |record| {
        record.claim_runtime_stop(
            crate::state::RuntimeStopOwnerKind::LostRuntimeTerminalization,
            f.token.clone(),
        );
    });
    assert_eq!(public_stop(&f).await, StatusCode::CONFLICT);
    assert_eq!(f.queue_ids(), [id.clone()]);
    view(&f, &id, Stage::Queued);
}

#[tokio::test]
async fn public_stop_in_error_durably_withdraws_the_refused_report_after_rollback() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let mut f = Fixture::new(state, "error-stop");
    let original = enqueue(&f, "refused");
    f.state
        .settle_queued_prompt_durability(&f.session, &original, &nonce(&f, &original), Ok(()));
    let attempt = writer.take(HeldFence::WriteAhead);
    let proof = f.delivery(&original).unwrap().write_ahead;
    drop(std::mem::replace(&mut f.prompts, mpsc::channel().1));
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, &original, &proof, Ok(()));
    attempt.finish(Ok(()));
    let id = f.queue_ids()[0].clone();
    let row_nonce = nonce(&f, &id);
    let row = writer.take(HeldFence::Durability);
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &row_nonce, Ok(()));
    row.finish(Ok(()));
    f.state.shutdown_persist_blocking();
    drop(writer);
    {
        let inner = f.state.inner.lock().unwrap();
        assert_eq!(
            inner.sessions[inner.find_session_index(&f.session).unwrap()]
                .session
                .status,
            SessionStatus::Error
        );
    }
    view(&f, &id, Stage::Queued);

    // A disconnected writer commits synchronously. A directory cannot be a SQLite file.
    let saved = f.state.persistence_path.clone();
    f.state.persistence_path = Arc::new(f._root.path().to_path_buf());
    assert_eq!(public_stop(&f).await, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(f.queue_ids(), [id.clone()]);
    assert!(!queue_paused(&f));
    view(&f, &id, Stage::Queued);

    f.state.persistence_path = saved;
    assert_eq!(public_stop(&f).await, StatusCode::OK);
    let restored = load_state(f.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let record = &restored.sessions[restored.find_session_index(&f.session).unwrap()];
    assert!(record.queued_prompts.is_empty());
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert_eq!(
        restored.published_session_waits.lock().unwrap().by_session[&f.session][0].delivery,
        Stage::Stopped
    );
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &row_nonce, Ok(()));
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, &original, &proof, Ok(()));
    assert!(f.queue_ids().is_empty());
    assert_eq!(f.delivery(&id).unwrap().attempt, 0);
    view(&f, &id, Stage::Stopped);
}

// Close the real command receiver, then park the dispatch thread at one
// boundary of synchronous rejection, before its outer outcome callback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_refusal_retains_the_report_and_a_send_during_the_claim() {
    channel_refusal(RefusalPhase::Claim, true, false).await;
    channel_refusal(RefusalPhase::Claim, true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_refusal_keeps_fifo_after_release_and_never_retries_itself() {
    channel_refusal(RefusalPhase::Released, false, false).await;
    channel_refusal(RefusalPhase::Released, true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_refusal_reserves_the_head_at_the_first_unlock() {
    channel_refusal(RefusalPhase::FirstUnlock, true, false).await;
    channel_refusal(RefusalPhase::FirstUnlock, false, false).await;
}

#[derive(Clone, Copy)]
enum RefusalPhase {
    FirstUnlock,
    Claim,
    Released,
}

async fn channel_refusal(phase: RefusalPhase, send: bool, fail_proof: bool) {
    let during_claim = !matches!(phase, RefusalPhase::Released);
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let mut f = Fixture::new(state, "closed-channel");
    let id = enqueue(&f, "unsent-report");
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &nonce(&f, &id), Ok(()));
    let original = writer.take(HeldFence::WriteAhead);
    let proof = f.delivery(&id).unwrap().write_ahead;
    drop(std::mem::replace(&mut f.prompts, mpsc::channel().1));
    let (park, parked) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let state = f.state.clone();
    let session = f.session.clone();
    let worker = std::thread::spawn(move || {
        let hook = match phase {
            RefusalPhase::FirstUnlock => &crate::api::TEST_CHANNEL_REFUSED,
            RefusalPhase::Claim => &crate::turn::TEST_REFUSAL_CLAIM,
            RefusalPhase::Released => &crate::turn::TEST_REFUSAL_RELEASE,
        };
        hook.set(Some(Box::new(move || {
            park.send(()).unwrap();
            phase_sync::receive(&released, "continue the rejected dispatch");
        })));
        state.settle_prompt_delivery_write_ahead(&session, &id, &proof, Ok(()));
    });
    phase_sync::receive(&parked, "real provider channel refused the command");
    let reserved = f.queue_ids();
    if !during_claim {
        (f.token, f.runtime_input, f.prompts) =
            install_test_claude_runtime(&f.state, &f.session, "after-release");
    }
    if send {
        composer_send(&f.state, &f.session, "independent human").await;
    }
    release.send(()).unwrap();
    worker.join().unwrap();
    original.finish(Ok(()));
    assert_eq!(
        reserved.len(),
        1,
        "the claim and Error must both reserve the FIFO head"
    );
    if during_claim {
        (f.token, f.runtime_input, f.prompts) =
            install_test_claude_runtime(&f.state, &f.session, "after-claim");
    }
    let row = writer.take(HeldFence::Durability);
    let queue = f.queue_ids();
    assert_eq!(queue.len(), 1 + usize::from(send));
    let replacement = &queue[0];
    assert_eq!(reserved[0], *replacement);
    assert_eq!(f.delivery(replacement).unwrap().attempt, 0);
    if fail_proof {
        f.state.settle_queued_prompt_durability(
            &f.session,
            replacement,
            &nonce(&f, replacement),
            Err(PersistFenceError::Deadline),
        );
        row.finish(Ok(()));
        f.state.persist_settlement_lifetime.stop_and_join();
        assert_eq!(queue, f.queue_ids());
        assert_eq!(f.delivery(replacement).unwrap().attempt, 0);
        assert!(
            view(&f, replacement, Stage::Queued)["reason"]
                .as_str()
                .unwrap()
                .contains("Deadline")
        );
        assert_eq!(f.delivered_prompts(), 0);
        return;
    }
    f.state.settle_queued_prompt_durability(
        &f.session,
        replacement,
        &nonce(&f, replacement),
        Ok(()),
    );
    row.finish(Ok(()));
    assert_eq!(
        f.delivery(replacement).unwrap().attempt,
        u32::from(send),
        "only a genuine Send may activate the replacement"
    );
    assert_eq!(f.delivered_prompts(), 0);
    if send {
        writer.take(HeldFence::WriteAhead).finish(Ok(()));
        let report = f.received_prompt("unsent report first");
        assert!(report.text.contains("unsent-report"));
        f.state.note_prompt_delivery_outcome(
            &f.session,
            Some(report.turn_generation),
            PromptDeliveryOutcome::Accepted,
        );
        f.state
            .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
            .unwrap();
        assert_eq!(
            f.received_prompt("accepted Human after the report").text,
            "independent human"
        );
        assert!(f.queue_ids().is_empty());
    }
    f.state.persist_settlement_lifetime.stop_and_join();
    assert_eq!(f.delivered_prompts(), 0);
}

#[tokio::test]
async fn one_resume_after_a_failed_replacement_write_carries_through_its_fresh_ack() {
    retry_replacement(Activation::Resume, true).await;
}

#[tokio::test]
async fn independent_send_retries_a_failed_wait_before_delivering_the_new_prompt() {
    retry_replacement(Activation::Direct, true).await;
}

#[tokio::test]
async fn composer_send_retries_a_failed_wait_before_the_accepted_human_prompt() {
    retry_replacement(Activation::Composer, true).await;
}

#[tokio::test]
async fn composer_send_during_replacement_uses_the_outstanding_proof_once() {
    retry_replacement(Activation::Composer, false).await;
}

#[tokio::test]
async fn a_pause_invalidates_the_composer_activation_before_the_row_ack() {
    retry_replacement(Activation::ComposerThenPause, false).await;
}

#[tokio::test]
async fn composer_send_during_refusal_needs_both_cleanup_and_the_row_ack() {
    for order in [
        Activation::CleanupFirst,
        Activation::RowFirst,
        Activation::SendAfterRow,
    ] {
        retry_replacement(order, false).await;
    }
    retry_replacement(Activation::WriteFailed, false).await;
    retry_replacement(Activation::CleanupFirst, true).await;
    retry_replacement(Activation::RowFirst, true).await;
}

#[tokio::test]
async fn composer_authority_is_rechecked_at_the_handoff_ack() {
    for change in [
        Activation::CancelCarrier,
        Activation::PauseDuringAttempt,
        Activation::ChangeHead,
        Activation::StopDuringAttempt,
    ] {
        retry_replacement(change, false).await;
    }
}

#[tokio::test]
async fn fresh_send_can_authorize_the_outstanding_attempt_without_reviving_its_old_owner() {
    retry_replacement(Activation::FreshSend, false).await;
    retry_replacement(Activation::WithdrawFreshSend, false).await;
}

#[tokio::test]
async fn confirmed_sends_survive_each_other_at_the_row_ack() {
    check_confirmed_sends(true).await;
}

#[tokio::test]
async fn confirmed_sends_survive_each_other_at_the_attempt_ack() {
    check_confirmed_sends(false).await;
    retry_replacement(Activation::AcrossPromotion(Crossing::Attempt), false).await;
}

#[tokio::test]
async fn human_confirmation_spans_the_row_and_attempt_ack_before_enqueue() {
    for order in [Crossing::Row, Crossing::CancelFirst] {
        retry_replacement(Activation::AcrossPromotion(order), false).await;
    }
}

#[tokio::test]
async fn attempt_ack_uses_the_surviving_send_after_capturing_the_first() {
    retry_replacement(Activation::AcrossPromotion(Crossing::AckCaptured), false).await;
}

#[tokio::test]
async fn a_late_human_confirmation_cannot_revive_a_withdrawn_wait_grant() {
    for order in [
        Crossing::CancelBoth,
        Crossing::Pause,
        Crossing::Stop,
        Crossing::NewAttempt,
    ] {
        retry_replacement(Activation::AcrossPromotion(order), false).await;
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Crossing {
    AckCaptured,
    Attempt,
    Row,
    CancelFirst,
    CancelBoth,
    Pause,
    Stop,
    NewAttempt,
}

async fn check_confirmed_sends(before_row: bool) {
    for cancel in [Cancel::First, Cancel::Second, Cancel::Both] {
        retry_replacement(Activation::TwoSends { before_row, cancel }, false).await;
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Cancel {
    First,
    Second,
    Both,
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Activation {
    RetryAfterCancel { stop: bool },
    ReleaseGap(retirement::ReleaseOrder),
    Shutdown(retirement::Shutdown),
    TwoSends { before_row: bool, cancel: Cancel },
    AcrossPromotion(Crossing),
    CleanupFirst,
    RowFirst,
    SendAfterRow,
    WriteFailed,
    CancelCarrier,
    PauseDuringAttempt,
    FreshSend,
    WithdrawFreshSend,
    ChangeHead,
    StopDuringAttempt,
    Resume,
    Direct,
    Composer,
    ComposerThenPause,
}

pub(in crate::tests) async fn composer_send(state: &AppState, session: &str, text: &str) {
    let (status, body): (StatusCode, Value) = request_json(
        &app_router(state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{}/messages", session))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"text":text,"origin":"human"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

async fn retry_replacement(activation: Activation, failed: bool) {
    let send = activation != Activation::Resume;
    let mut state = test_app_state();
    let crossing = matches!(
        activation,
        Activation::AcrossPromotion(_)
            | Activation::ReleaseGap(_)
            | Activation::Shutdown(_)
            | Activation::RetryAfterCancel { .. }
    );
    if crossing {
        state.select_test_scripted_engram_budget_clock();
    }
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "refusal-retry");
    if crossing {
        let project = create_test_project(&f.state, f._root.path(), "Send crossing promotion");
        let mut inner = f.state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|p| p.id == project)
            .unwrap()
            .engram = Some(Default::default());
        inner.session_mut(&f.session).unwrap().session.project_id = Some(project);
        f.state.commit_locked(&mut inner).unwrap();
    }
    let (turn, stale) = retirement::hold_refused_replacement(&f, &writer);
    let replacement = f.queue_ids()[0].clone();
    let first = nonce(&f, &replacement);
    if failed {
        f.state.settle_queued_prompt_durability(
            &f.session,
            &replacement,
            &first,
            Err(PersistFenceError::Deadline),
        );
    }
    let cleanup = || {
        if activation == Activation::RowFirst {
            assert!(
                f.state
                    .fail_turn_if_runtime_matches_or_missing(&f.session, &f.token, turn, "refused")
                    .unwrap()
            );
        } else {
            f.state
                .fail_turn_if_runtime_matches(&f.session, &f.token, "refused")
                .unwrap();
        }
    };
    let before_cleanup = matches!(
        activation,
        Activation::RowFirst
            | Activation::CleanupFirst
            | Activation::SendAfterRow
            | Activation::WriteFailed
    );
    if !before_cleanup {
        cleanup();
    }
    if activation == Activation::SendAfterRow {
        f.state
            .settle_queued_prompt_durability(&f.session, &replacement, &first, Ok(()));
    }
    if failed {
        assert!(
            view(&f, &replacement, Stage::Queued)["reason"]
                .as_str()
                .unwrap()
                .contains("Deadline")
        );
    }
    if send {
        if activation != Activation::Direct {
            composer_send(&f.state, &f.session, "next user prompt").await;
        } else {
            assert!(matches!(
                f.state
                    .dispatch_turn(
                        &f.session,
                        SendMessageRequest {
                            text: "next user prompt".into(),
                            expanded_text: None,
                            attachments: Vec::new(),
                            source_session_id: None,
                            source_mailbox: None,
                        }
                    )
                    .unwrap(),
                DispatchTurnResult::Queued
            ));
        }
        assert_eq!(f.queue_ids().len(), 2);
        assert_eq!(f.queue_ids()[0], replacement);
    } else {
        f.state.resume_session_queue(&f.session).unwrap();
    }
    if retirement::exercise_retry(&f, &writer, &replacement, activation).await {
        stale.finish(Ok(()));
        return;
    }
    if let Activation::AcrossPromotion(order) = activation {
        let begin = || {
            f.state
                .settle_queued_prompt_durability(&f.session, &replacement, &first, Ok(()));
            writer.take(HeldFence::WriteAhead)
        };
        let attempt = (order == Crossing::Attempt).then(begin);
        let original = f.queue_ids()[1].clone();
        writer.hold_next_human.store(true, Ordering::SeqCst);
        let (state, session) = (f.state.clone(), f.session.clone());
        let send = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(composer_send(&state, &session, "across promotion"));
        });
        let human = writer.take(HeldFence::Human);
        let second = f.queue_ids()[2].clone();
        assert_eq!(
            f.delivery(&replacement).unwrap().attempt,
            u32::from(order == Crossing::Attempt)
        );
        let mut attempt = attempt.unwrap_or_else(begin);
        stale.finish(Ok(()));
        let mut proof = f.delivery(&replacement).unwrap().write_ahead;
        let mut carrier = original;
        if order == Crossing::NewAttempt {
            f.state.settle_prompt_delivery_write_ahead(
                &f.session,
                &replacement,
                &proof,
                Err(PersistFenceError::Deadline),
            );
            attempt.finish(Ok(()));
            f.state.cancel_queued_prompt(&f.session, &carrier).unwrap();
            composer_send(&f.state, &f.session, "new attempt owner").await;
            carrier = f.queue_ids()[2].clone();
            attempt = writer.take(HeldFence::WriteAhead);
            let next = f.delivery(&replacement).unwrap().write_ahead;
            assert_ne!(next, proof);
            proof = next;
        }
        let (state, session) = (f.state.clone(), f.session.clone());
        let withdrawn = second.clone();
        let phase: Box<dyn FnOnce()> = Box::new(move || {
            if order == Crossing::CancelFirst {
                state.cancel_queued_prompt(&session, &carrier).unwrap();
            }
            if order == Crossing::Pause {
                let mut inner = state.inner.lock().unwrap();
                let record = inner.session_mut(&session).unwrap();
                record.set_auto_dispatch_blocked(true);
                record.set_auto_dispatch_blocked(false);
                state.commit_locked(&mut inner).unwrap();
            }
            if order == Crossing::Stop {
                state.stop_session(&session).unwrap();
            }
            human.finish(Ok(()));
            send.join().unwrap();
            if !matches!(order, Crossing::CancelFirst | Crossing::Stop) {
                state.cancel_queued_prompt(&session, &carrier).unwrap();
            }
            if order == Crossing::CancelBoth {
                state.cancel_queued_prompt(&session, &withdrawn).unwrap();
            }
        });
        if order == Crossing::AckCaptured {
            crate::prompt_queue::wait_delivery::TEST_WAIT_ACK_OWNER_CAPTURED.set(Some(phase));
        } else {
            crate::api::TEST_BEFORE_PROVIDER_SEND.set(Some(phase));
        }
        f.state
            .settle_prompt_delivery_write_ahead(&f.session, &replacement, &proof, Ok(()));
        attempt.finish(Ok(()));
        if order == Crossing::Stop {
            view(&f, &replacement, Stage::Stopped);
            assert_eq!(f.delivered_prompts(), 0);
            return;
        }
        if matches!(
            order,
            Crossing::CancelBoth | Crossing::Pause | Crossing::NewAttempt
        ) {
            assert_eq!(f.delivered_prompts(), 0, "{order:?}");
            let queue = f.queue_ids();
            assert_eq!(
                queue.len(),
                if order == Crossing::CancelBoth { 1 } else { 2 }
            );
            assert_ne!(queue[0], replacement);
            writer.take(HeldFence::Durability).finish(Ok(()));
            f.state.persist_settlement_lifetime.stop_and_join();
            assert_eq!(f.delivery(&queue[0]).unwrap().attempt, 0);
            assert_eq!(f.delivered_prompts(), 0);
            return;
        }
        assert_eq!(
            f.queue_ids(),
            [second],
            "the confirmed second Send still owns the promoted attempt"
        );
        let report = f.received_prompt("retry across promotion");
        assert!(report.text.contains("retry-me"));
        f.state.note_prompt_delivery_outcome(
            &f.session,
            Some(report.turn_generation),
            PromptDeliveryOutcome::Accepted,
        );
        f.state
            .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
            .unwrap();
        assert_eq!(f.received_prompt("second Send").text, "across promotion");
        assert!(f.queue_ids().is_empty());
        assert_eq!(f.delivered_prompts(), 0);
        return;
    }
    if let Activation::TwoSends { before_row, cancel } = activation {
        let row_ack = || {
            f.state
                .settle_queued_prompt_durability(&f.session, &replacement, &first, Ok(()))
        };
        if !before_row {
            row_ack();
        }
        let before = f.delivery(&replacement).unwrap();
        assert_eq!(before.attempt, u32::from(!before_row));
        composer_send(&f.state, &f.session, "another send").await;
        let queue = f.queue_ids();
        assert_eq!(queue.len(), 3);
        assert_eq!(nonce(&f, &replacement), first);
        assert_eq!(
            f.delivery(&replacement).unwrap().write_ahead,
            before.write_ahead
        );
        if cancel != Cancel::Second {
            f.state.cancel_queued_prompt(&f.session, &queue[1]).unwrap();
        }
        if cancel != Cancel::First {
            f.state.cancel_queued_prompt(&f.session, &queue[2]).unwrap();
        }
        row_ack();
        stale.finish(Ok(()));
        let receipt = f.delivery(&replacement).unwrap();
        let withdrawn = cancel == Cancel::Both;
        assert_eq!(
            receipt.attempt,
            u32::from(!before_row || !withdrawn),
            "{activation:?}"
        );
        if receipt.attempt == 1 {
            let attempt = writer.take(HeldFence::WriteAhead);
            f.state.settle_prompt_delivery_write_ahead(
                &f.session,
                &replacement,
                &receipt.write_ahead,
                Ok(()),
            );
            attempt.finish(Ok(()));
        }
        if withdrawn {
            assert_eq!(f.queue_ids(), [replacement.clone()]);
            assert_eq!(
                f.delivery(&replacement).unwrap().disposition,
                PromptDeliveryDisposition::Pending
            );
        } else {
            assert_eq!(f.queue_ids().len(), 1, "{activation:?}");
            let report = f.received_prompt("one retry for the surviving Send");
            assert!(report.text.contains("retry-me"));
            f.state.note_prompt_delivery_outcome(
                &f.session,
                Some(report.turn_generation),
                PromptDeliveryOutcome::Accepted,
            );
            f.state
                .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
                .unwrap();
            assert_eq!(
                f.received_prompt("surviving Send").text,
                if cancel == Cancel::First {
                    "another send"
                } else {
                    "next user prompt"
                }
            );
            assert!(f.queue_ids().is_empty());
        }
        f.state.persist_settlement_lifetime.stop_and_join();
        assert_eq!(f.delivered_prompts(), 0);
        return;
    }
    if activation == Activation::WriteFailed {
        f.state.settle_queued_prompt_durability(
            &f.session,
            &replacement,
            &first,
            Err(PersistFenceError::Deadline),
        );
        cleanup();
        stale.finish(Ok(()));
        f.state.persist_settlement_lifetime.stop_and_join();
        assert!(
            view(&f, &replacement, Stage::Queued)["reason"]
                .as_str()
                .unwrap()
                .contains("Deadline")
        );
        assert_eq!(f.delivery(&replacement).unwrap().attempt, 0);
        assert_eq!(f.delivered_prompts(), 0);
        assert_eq!(f.queue_ids().len(), 2);
        return;
    }
    if before_cleanup {
        if activation == Activation::RowFirst {
            f.state.settle_queued_prompt_durability(
                &f.session,
                &replacement,
                &nonce(&f, &replacement),
                Ok(()),
            );
        }
        assert_eq!(
            f.delivery(&replacement).unwrap().attempt,
            0,
            "{activation:?}"
        );
        cleanup();
    }
    if failed {
        assert_ne!(first, nonce(&f, &replacement));
        let fresh = writer.take(HeldFence::Durability);
        f.state
            .settle_queued_prompt_durability(&f.session, &replacement, &first, Ok(()));
        assert_eq!(
            f.delivery(&replacement).unwrap().attempt,
            u32::from(activation == Activation::RowFirst)
        );
        stale.finish(Ok(()));
        fresh.finish(Ok(()));
    } else {
        assert_eq!(first, nonce(&f, &replacement));
        if activation == Activation::ComposerThenPause {
            f.set_paused(true);
            f.set_paused(false);
            f.state
                .settle_queued_prompt_durability(&f.session, &replacement, &first, Ok(()));
            stale.finish(Ok(()));
            f.state.persist_settlement_lifetime.stop_and_join();
            assert_eq!(f.delivery(&replacement).unwrap().attempt, 0);
            assert_eq!(f.queue_ids().len(), 2);
            assert_eq!(f.delivered_prompts(), 0);
            return;
        }
        stale.finish(Ok(()));
    }
    let attempt = writer.take(HeldFence::WriteAhead);
    let receipt = f.delivery(&replacement).unwrap();
    assert_eq!(receipt.attempt, 1);
    if matches!(
        activation,
        Activation::FreshSend | Activation::WithdrawFreshSend
    ) {
        f.set_paused(true);
        f.set_paused(false);
        composer_send(&f.state, &f.session, "fresh send").await;
        assert_eq!(f.queue_ids().len(), 3);
        assert_eq!(
            f.delivery(&replacement).unwrap().write_ahead,
            receipt.write_ahead
        );
        assert_eq!(f.delivered_prompts(), 0);
        if activation == Activation::WithdrawFreshSend {
            f.state
                .cancel_queued_prompt(&f.session, &f.queue_ids()[2])
                .unwrap();
            f.state.settle_prompt_delivery_write_ahead(
                &f.session,
                &replacement,
                &receipt.write_ahead,
                Ok(()),
            );
            attempt.finish(Ok(()));
            assert_eq!(
                f.delivery(&replacement).unwrap().disposition,
                PromptDeliveryDisposition::Pending
            );
            assert_eq!(f.queue_ids().len(), 2);
            assert_eq!(f.delivered_prompts(), 0);
            return;
        }
    }
    if matches!(
        activation,
        Activation::CancelCarrier
            | Activation::PauseDuringAttempt
            | Activation::ChangeHead
            | Activation::StopDuringAttempt
    ) {
        match activation {
            Activation::CancelCarrier => {
                f.state
                    .cancel_queued_prompt(&f.session, &f.queue_ids()[1])
                    .unwrap();
            }
            Activation::PauseDuringAttempt => {
                f.set_paused(true);
                f.set_paused(false);
            }
            Activation::ChangeHead => with_record(&f, |record| {
                record.queued_prompts.swap(0, 1);
                sync_pending_prompts(record);
            }),
            // Isolate the Stop generation even if the owner subsequently
            // releases the session without withdrawing or pausing the queue.
            Activation::StopDuringAttempt => with_record(&f, |record| {
                record.claim_runtime_stop(
                    crate::state::RuntimeStopOwnerKind::UserStop,
                    f.token.clone(),
                );
                record.clear_runtime_stop();
            }),
            _ => unreachable!(),
        }
        f.state.settle_prompt_delivery_write_ahead(
            &f.session,
            &replacement,
            &receipt.write_ahead,
            Ok(()),
        );
        attempt.finish(Ok(()));
        assert_eq!(f.delivered_prompts(), 0, "{activation:?}");
        assert_eq!(
            f.delivery(&replacement).unwrap().disposition,
            PromptDeliveryDisposition::Pending
        );
        if activation == Activation::ChangeHead {
            assert_ne!(f.queue_ids()[0], replacement);
            return;
        }
        f.state.resume_session_queue(&f.session).unwrap();
        let fresh = writer.take(HeldFence::WriteAhead);
        assert_ne!(
            receipt.write_ahead,
            f.delivery(&replacement).unwrap().write_ahead
        );
        fresh.finish(Ok(()));
    } else {
        attempt.finish(Ok(()));
    }
    let report = f.received_prompt("one independent retry");
    assert!(report.text.contains("retry-me"));
    assert_eq!(f.delivered_prompts(), 0);
    if send && activation != Activation::CancelCarrier {
        f.state.note_prompt_delivery_outcome(
            &f.session,
            Some(report.turn_generation),
            PromptDeliveryOutcome::Accepted,
        );
        f.state
            .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
            .unwrap();
        assert_eq!(
            f.received_prompt("user prompt after report").text,
            "next user prompt"
        );
        if activation == Activation::FreshSend {
            f.state
                .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
                .unwrap();
            assert_eq!(
                f.received_prompt("second prompt in FIFO order").text,
                "fresh send"
            );
        }
        assert_eq!(f.delivered_prompts(), 0);
        assert!(f.queue_ids().is_empty());
    }
}

#[test]
fn workflow_stop_owns_the_refused_wait_before_live_or_recovered_requeue() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "workflow-refusal");
    let id = enqueue(&f, "withdraw-me");
    f.state.request_queued_prompt_durability(&f.session, &id);
    writer.take(HeldFence::Durability).finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let turn = f.received_prompt("initial handoff").turn_generation;
    let saved = {
        let mut inner = f.state.inner.lock().unwrap();
        let index = inner.find_session_index(&f.session).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        assert_eq!(
            crate::prompt_queue::apply_prompt_delivery_outcome(
                record,
                turn,
                PromptDeliveryOutcome::Rejected("pre-send refusal".into())
            ),
            Some(id.clone())
        );
        assert!(record.queued_prompts.is_empty());
        inner.orchestrator_instances.push(serde_json::from_value(json!({
            "id":"workflow", "templateId":"template", "status":"stopped", "createdAt":stamp_now(),
            "templateSnapshot":{"id":"template","name":"Workflow","createdAt":stamp_now(),"updatedAt":stamp_now()},
            "sessionInstances":[{"templateSessionId":"owner","sessionId":f.session}]
        })).unwrap());
        f.state.commit_locked(&mut inner).unwrap();
        let saved = PersistedState::from_inner(&inner);
        crate::session::clear_stopped_orchestrator_queued_prompts(&mut inner, index);
        f.state.commit_locked(&mut inner).unwrap();
        saved
    };
    assert!(
        f.state
            .requeue_rejected_prompt_delivery_at(&f.session, &id, true)
            .is_err()
    );
    assert!(f.queue_ids().is_empty());
    view(&f, &id, Stage::Stopped);

    let recovered = test_app_state();
    *recovered.inner.lock().unwrap() = saved.into_inner().unwrap();
    recovered.request_recovered_wait_rows();
    let inner = recovered.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
    assert!(record.queued_prompts.is_empty());
    assert!(record.prompt_deliveries[&id].entry.is_none());
    assert_eq!(
        inner.published_session_waits.lock().unwrap().by_session[&f.session][0].delivery,
        Stage::Stopped
    );
}

fn install_workflow(f: &Fixture) {
    install_workflow_members(f, &[&f.session]);
}

fn install_workflow_members(f: &Fixture, members: &[&str]) {
    let instances = members
        .iter()
        .enumerate()
        .map(|(i, id)| json!({"templateSessionId": format!("member-{i}"), "sessionId":id}))
        .collect::<Vec<_>>();
    {
        let mut inner = f.state.inner.lock().unwrap();
        inner.orchestrator_instances.push(serde_json::from_value(json!({
            "id":"workflow", "templateId":"template", "status":"running", "createdAt":stamp_now(),
            "templateSnapshot":{"id":"template","name":"Workflow","createdAt":stamp_now(),"updatedAt":stamp_now()},
            "sessionInstances":instances
        })).unwrap());
        f.state.commit_locked(&mut inner).unwrap();
    }
}

#[test]
fn workflow_stop_covers_a_second_members_attempt_ack() {
    workflow_pair(ReportPhase::Attempt, StopResult::Success);
    workflow_pair(ReportPhase::Row, StopResult::Success);
}

#[test]
fn workflow_stop_covers_a_promoted_report_before_the_provider_send() {
    workflow_pair(ReportPhase::Promoted, StopResult::Success);
    workflow_pair(ReportPhase::AfterStop, StopResult::Success);
    // A fails to stop but B's runtime is successfully retired.
    workflow_pair(ReportPhase::Promoted, StopResult::Partial);
}

#[test]
fn workflow_stop_preserves_a_second_members_accepted_turn() {
    workflow_pair(ReportPhase::Started, StopResult::Success);
}

#[test]
fn workflow_abort_releases_only_a_still_authorized_second_member() {
    for phase in [
        ReportPhase::Attempt,
        ReportPhase::Row,
        ReportPhase::Promoted,
    ] {
        workflow_pair(phase, StopResult::Abort);
        workflow_pair(phase, StopResult::AbortAfterPause);
    }
}

#[test]
fn workflow_abort_uses_the_surviving_send_after_the_attempt_ack() {
    workflow_pair(ReportPhase::Attempt, StopResult::FreshBeforeCancel);
}

#[test]
fn workflow_abort_rechecks_the_human_that_activated_the_promoted_retry() {
    workflow_pair(ReportPhase::Promoted, StopResult::KeepCarrier);
    workflow_pair(ReportPhase::Promoted, StopResult::CancelCarrier);
    workflow_pair(ReportPhase::Promoted, StopResult::FreshCarrier);
    workflow_pair(ReportPhase::Promoted, StopResult::FreshBeforeCancel);
}

#[derive(Clone, Copy, PartialEq)]
enum ReportPhase {
    Row,
    Attempt,
    Promoted,
    AfterStop,
    Started,
}

#[derive(Clone, Copy, PartialEq)]
enum StopResult {
    Success,
    Partial,
    Abort,
    AbortAfterPause,
    KeepCarrier,
    CancelCarrier,
    FreshCarrier,
    FreshBeforeCancel,
}

// A parks inside synchronous shutdown. B crosses the chosen boundary on
// the real delivery path before A's shutdown result becomes available.
fn workflow_pair(phase: ReportPhase, result: StopResult) {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let a = Fixture::new(state.clone(), "workflow-active");
    let b = Fixture::new(state.clone(), "workflow-native");
    hand_off_through_held_fences(&a, &writer, "ordinary turn A");
    let turn = a.received_prompt("ordinary turn A").turn_generation;
    state.note_prompt_delivery_outcome(&a.session, Some(turn), PromptDeliveryOutcome::Accepted);
    let parked = phase_sync::ParkedProcess::spawn();
    with_record(&a, |record| {
        let SessionRuntime::Claude(handle) = &mut record.runtime else {
            unreachable!()
        };
        handle.process = parked.process.clone();
    });
    let failed = result != StopResult::Success;
    // For a promoted report let B's own Stop fail. This also exercises
    // transferring its prepared command across the failed claim.
    let member_b = (phase == ReportPhase::Promoted
        && !matches!(result, StopResult::Success | StopResult::Partial))
    .then(phase_sync::ParkedProcess::spawn);
    if let Some(process) = &member_b {
        with_record(&b, |record| {
            let SessionRuntime::Claude(handle) = &mut record.runtime else {
                unreachable!()
            };
            handle.process = process.process.clone();
        });
    }
    let failure = failed.then(|| {
        force_test_kill_child_process_failure(
            &member_b.as_ref().unwrap_or(&parked).process,
            "Claude",
        )
    });
    let mut id = enqueue(&b, "second-member");
    let send = |text: &str| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(composer_send(&state, &b.session, text));
    };
    let mut carrier = if matches!(
        result,
        StopResult::KeepCarrier
            | StopResult::CancelCarrier
            | StopResult::FreshCarrier
            | StopResult::FreshBeforeCancel
    ) {
        state.settle_queued_prompt_durability(&b.session, &id, &nonce(&b, &id), Ok(()));
        writer.take(HeldFence::WriteAhead).finish(Ok(()));
        let turn = b.received_prompt("first B attempt").turn_generation;
        state.note_prompt_delivery_outcome(
            &b.session,
            Some(turn),
            PromptDeliveryOutcome::Rejected("before send".into()),
        );
        state
            .fail_turn_if_runtime_matches(&b.session, &b.token, "refused")
            .unwrap();
        id = b.queue_ids()[0].clone();
        send("activate B");
        assert_eq!(b.delivery(&id).unwrap().attempt, 0);
        Some(b.queue_ids()[1].clone())
    } else {
        state.request_queued_prompt_durability(&b.session, &id);
        None
    };
    install_workflow_members(&a, &[&a.session, &b.session]);
    let row = writer.take(HeldFence::Durability);
    let row_ack =
        || state.settle_queued_prompt_durability(&b.session, &id, &nonce(&b, &id), Ok(()));
    let attempt = (phase != ReportPhase::Row).then(|| {
        row_ack();
        writer.take(HeldFence::WriteAhead)
    });
    let proof = b.delivery(&id).unwrap().write_ahead;
    let attempt_ack = || state.settle_prompt_delivery_write_ahead(&b.session, &id, &proof, Ok(()));
    let accepted = (phase == ReportPhase::Started).then(|| {
        attempt_ack();
        let turn = b.received_prompt("B started before Stop").turn_generation;
        state.note_prompt_delivery_outcome(&b.session, Some(turn), PromptDeliveryOutcome::Accepted);
        let receipt = view(&b, &id, Stage::Started);
        assert_eq!(receipt["turnGeneration"], turn);
        receipt
    });
    let mut prepared = matches!(phase, ReportPhase::Promoted | ReportPhase::AfterStop).then(|| {
        let (at_send, ready) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (state, session, id, proof) =
            (state.clone(), b.session.clone(), id.clone(), proof.clone());
        let dispatch = std::thread::spawn(move || {
            crate::api::TEST_BEFORE_PROVIDER_SEND.set(Some(Box::new(move || {
                at_send.send(()).unwrap();
                phase_sync::receive(&resume, "resume B's prepared handoff");
            })));
            state.settle_prompt_delivery_write_ahead(&session, &id, &proof, Ok(()));
        });
        phase_sync::receive(&ready, "B promoted before Stop");
        assert_eq!(b.queue_ids(), carrier.as_slice());
        (release, dispatch)
    });

    let gate = install_test_stop_fence_gate(&state, &a.session);
    let stopping = state.clone();
    let stop = std::thread::spawn(move || stopping.stop_orchestrator_instance("workflow"));
    gate.wait_until_claimed();
    match phase {
        ReportPhase::Row => row_ack(),
        ReportPhase::Attempt => attempt_ack(),
        ReportPhase::Promoted => {
            let (release, dispatch) = prepared.take().unwrap();
            release.send(()).unwrap();
            dispatch.join().unwrap();
        }
        ReportPhase::AfterStop | ReportPhase::Started => {}
    }
    let premature = b.delivered_prompts();
    let fresh = matches!(
        result,
        StopResult::FreshCarrier | StopResult::FreshBeforeCancel
    );
    if result == StopResult::FreshBeforeCancel {
        send("fresh activation");
    }
    if result == StopResult::CancelCarrier || fresh {
        state
            .cancel_queued_prompt(&b.session, carrier.as_ref().unwrap())
            .unwrap();
        if result == StopResult::FreshCarrier {
            send("fresh activation");
        }
        let queue = b.queue_ids();
        assert_eq!(
            queue.len(),
            usize::from(fresh) + usize::from(phase == ReportPhase::Attempt)
        );
        carrier = fresh.then(|| queue.last().unwrap().clone());
    }
    if result == StopResult::AbortAfterPause {
        b.set_paused(true);
        b.set_paused(false);
    }
    gate.release();
    let stopped = stop.join().unwrap();
    if let Some((release, dispatch)) = prepared {
        release.send(()).unwrap();
        dispatch.join().unwrap();
    }
    drop(failure);
    assert_eq!(stopped.is_err(), failed);
    assert_eq!(
        premature, 0,
        "no native provider command during Workflow Stop"
    );
    row.finish(Ok(()));
    if let Some(attempt) = attempt {
        attempt.finish(Ok(()));
    }
    if let Some(receipt) = accepted {
        assert_eq!(view(&b, &id, Stage::Started), receipt);
    } else if !failed || result == StopResult::Partial {
        view(&b, &id, Stage::Stopped);
        assert!(b.queue_ids().is_empty());
    } else if matches!(
        result,
        StopResult::Abort
            | StopResult::KeepCarrier
            | StopResult::FreshCarrier
            | StopResult::FreshBeforeCancel
    ) {
        if phase == ReportPhase::Row {
            writer.take(HeldFence::WriteAhead).finish(Ok(()));
        }
        if phase == ReportPhase::Attempt && fresh {
            assert_eq!(
                b.queue_ids(),
                carrier.as_slice(),
                "report promoted on abort"
            );
        }
        let report = b.received_prompt("authorized B after abort");
        assert!(report.text.contains("second-member"));
        if let Some(human) = carrier {
            assert_eq!(b.queue_ids(), [human]);
            state.note_prompt_delivery_outcome(
                &b.session,
                Some(report.turn_generation),
                PromptDeliveryOutcome::Accepted,
            );
            view(&b, &id, Stage::Started);
            state
                .finish_turn_ok_if_runtime_matches(&b.session, &b.token)
                .unwrap();
            let expected = if fresh {
                "fresh activation"
            } else {
                "activate B"
            };
            assert_eq!(b.received_prompt("Human after B").text, expected);
            assert!(b.queue_ids().is_empty());
        }
    } else if phase == ReportPhase::Promoted {
        let queue = b.queue_ids();
        assert_eq!(queue.len(), 1);
        view(&b, &queue[0], Stage::Queued);
        writer.take(HeldFence::Durability).finish(Ok(()));
    } else {
        assert_eq!(b.queue_ids(), [id.clone()]);
        view(&b, &id, Stage::Queued);
    }
    state.persist_settlement_lifetime.stop_and_join();
    if result == StopResult::CancelCarrier {
        let queue = b.queue_ids();
        assert_eq!(queue.len(), 1);
        view(&b, &queue[0], Stage::Queued);
        assert_eq!(b.delivery(&queue[0]).unwrap().attempt, 0);
    }
    assert_eq!(b.delivered_prompts(), 0, "no late or duplicate B command");
}

#[test]
fn workflow_stop_transfers_the_held_head_wake_only_on_shutdown_failure() {
    for case in ["success", "failure", "changed head", "pause", "later stop"] {
        let failed = case != "success";
        let mut state = test_app_state();
        let writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "workflow-stop-wake");
        hand_off_through_held_fences(&f, &writer, "earlier workflow turn");
        let turn = f.received_prompt("workflow turn").turn_generation;
        f.state.note_prompt_delivery_outcome(
            &f.session,
            Some(turn),
            PromptDeliveryOutcome::Accepted,
        );
        let id = enqueue(&f, "workflow-wait");
        f.state.request_queued_prompt_durability(&f.session, &id);
        let row = writer.take(HeldFence::Durability);
        install_workflow(&f);
        let parked = phase_sync::ParkedProcess::spawn();
        {
            let mut inner = f.state.inner.lock().unwrap();
            let index = inner.find_session_index(&f.session).unwrap();
            let record = &mut inner.sessions[index];
            let SessionRuntime::Claude(handle) = &mut record.runtime else {
                unreachable!()
            };
            handle.process = parked.process.clone();
        }
        let failure =
            failed.then(|| force_test_kill_child_process_failure(&parked.process, "Claude"));
        let gate = install_test_stop_fence_gate(&f.state, &f.session);
        let state = f.state.clone();
        let stop = std::thread::spawn(move || state.stop_orchestrator_instance("workflow"));
        gate.wait_until_claimed();
        f.state
            .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
            .unwrap();
        gate.release();
        let stopped = stop.join().unwrap();
        drop(failure);
        assert_eq!(stopped.is_err(), failed);
        assert_eq!(f.delivered_prompts(), 0);
        if failed {
            assert_eq!(f.queue_ids(), vec![id.clone()]);
            assert_eq!(
                f.state
                    .inner
                    .lock()
                    .unwrap()
                    .sessions
                    .iter()
                    .find(|r| r.session.id == f.session)
                    .unwrap()
                    .session
                    .status,
                SessionStatus::Idle
            );
            match case {
                "pause" => {
                    f.set_paused(true);
                    f.set_paused(false);
                }
                "changed head" => {
                    f.enqueue_receipted("other head");
                    with_record(&f, |record| {
                        record.queued_prompts.swap(0, 1);
                        sync_pending_prompts(record);
                    });
                }
                "later stop" => {
                    f.state
                        .stop_idle_waiting_session(&f.session)
                        .unwrap()
                        .unwrap();
                }
                _ => {}
            }
            row.finish(Ok(()));
            if case != "failure" {
                f.state.persist_settlement_lifetime.stop_and_join();
                assert_eq!(f.delivery(&id).unwrap().attempt, 0, "{case}");
                assert_eq!(f.delivered_prompts(), 0);
                continue;
            }
            writer.take(HeldFence::WriteAhead).finish(Ok(()));
            assert!(
                f.received_prompt("surviving report")
                    .text
                    .contains("workflow-wait")
            );
        } else {
            assert!(f.queue_ids().is_empty());
            row.finish(Ok(()));
            f.state.persist_settlement_lifetime.stop_and_join();
            view(&f, &id, Stage::Stopped);
        }
        assert_eq!(f.delivered_prompts(), 0);
    }
}
