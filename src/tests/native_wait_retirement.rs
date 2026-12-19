// A promoted report still belongs to the child or runtime that accepted it.
// Park between promotion and the provider channel to exercise retirement.
use super::*;
use crate::tests::delegation_support::{
    finish_delegation_child_with_assistant_text, install_required_review_delegation,
    mark_delegation_as_unstructured_explorer,
};

fn confirm_attempt(f: &Fixture, writer: &DeliveryWriter, id: &str) {
    f.state
        .settle_queued_prompt_durability(&f.session, id, &nonce(f, id), Ok(()));
    let attempt = writer.take(HeldFence::WriteAhead);
    let proof = f.delivery(id).unwrap().write_ahead;
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, id, &proof, Ok(()));
    attempt.finish(Ok(()));
}

fn defer_for_revocation(
    f: &Fixture,
    writer: &DeliveryWriter,
    project: String,
) -> (String, crate::turn::EngramMcpRuntimeRevocationBatch, u64) {
    let id = enqueue(f, "passive-on-reset");
    let (tx, rx) = mpsc::channel();
    let (state, session) = (f.state.clone(), f.session.clone());
    crate::api::TEST_BEFORE_PROVIDER_SEND.set(Some(Box::new(move || {
        let mut inner = state.inner.lock().unwrap();
        inner
            .projects
            .iter_mut()
            .find(|p| p.id == project)
            .unwrap()
            .engram = Some(Default::default());
        let batch =
            crate::turn::claim_engram_mcp_runtime_revocations_locked(&mut inner, &[session]);
        state.commit_locked(&mut inner).unwrap();
        tx.send(batch).unwrap();
    })));
    confirm_attempt(f, writer, &id);
    let batch = phase_sync::receive(&rx, "revocation claimed the prepared handoff");
    let turn = with_record(f, |r| {
        assert_eq!(r.deferred_stop_callbacks.len(), 1);
        r.active_turn_generation
    });
    (id, batch, turn)
}

#[tokio::test]
async fn quarantined_claude_reset_preserves_the_deferred_wait_before_a_send() {
    let mut state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "deferred-reset");
    let project = install_claude_descriptor(&f);
    let parked = phase_sync::ParkedProcess::spawn();
    with_record(&f, |record| {
        let SessionRuntime::Claude(handle) = &mut record.runtime else {
            unreachable!()
        };
        handle.process = parked.process.clone();
    });
    let (id, batch, turn) = defer_for_revocation(&f, &writer, project);
    let failure = force_test_kill_child_process_failure(&parked.process, "Claude");
    let shutdown = f
        .state
        .shutdown_revoked_engram_mcp_runtimes(batch, "disable descriptor");
    let outcome = f.state.finalize_revoked_engram_mcp_runtimes(shutdown);
    assert_eq!(outcome.failures.len(), 1);
    with_record(&f, |r| {
        assert!(r.engram_mcp_runtime_quarantined && r.runtime_reset_required);
        assert!(r.runtime.matches_runtime_token(&f.token));
        assert!(r.deferred_stop_callbacks.is_empty());
        assert_eq!(r.active_turn_generation, turn);
    });
    assert_eq!(
        f.delivery(&id).unwrap().disposition,
        PromptDeliveryDisposition::Rejected
    );
    assert!(f.delivery(&id).unwrap().entry.is_some());
    assert_eq!(f.delivered_prompts(), 0);
    // An explicit retry can fail again. Neither a successor generation nor
    // an early replacement may escape while the old process is still owned.
    assert!(
        f.state
            .prepare_dedicated_runtime_reset_off_lock(&f.session, false)
            .is_err()
    );
    with_record(&f, |r| {
        assert!(r.engram_mcp_runtime_quarantined && r.runtime_reset_required);
        assert!(r.runtime.matches_runtime_token(&f.token));
        assert_eq!(r.active_turn_generation, turn);
        assert!(r.queued_prompts.is_empty());
        assert!(r.prompt_deliveries[&id].entry.is_some());
    });
    drop(failure);
    composer_send(&f.state, &f.session, "successor").await;
    let queue = f.queue_ids();
    assert_eq!(queue.len(), 2, "one replacement must precede the Human");
    assert_ne!(queue[0], id);
    with_record(&f, |r| {
        assert_eq!(r.active_turn_generation, turn);
        assert!(!r.engram_mcp_runtime_quarantined);
        assert!(matches!(r.runtime, SessionRuntime::None));
        assert_eq!(r.queued_prompts[1].pending_prompt.text, "successor");
    });
    writer.take(HeldFence::Durability).finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    f.state
        .handle_runtime_exit_if_matches(&f.session, &f.token, None)
        .unwrap();
    assert_eq!(f.queue_ids(), queue);
    assert_eq!(f.delivery(&queue[0]).unwrap().attempt, 0);
    view(&f, &queue[0], Stage::Queued);
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn cleanup_after_failed_revocation_cannot_prove_non_delivery_after_enqueue() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "enqueued-reset");
    let project = install_claude_descriptor(&f);
    let parked = phase_sync::ParkedProcess::spawn();
    with_record(&f, |record| {
        let SessionRuntime::Claude(handle) = &mut record.runtime else {
            unreachable!()
        };
        handle.process = parked.process.clone();
    });
    let id = enqueue(&f, "enqueued-before-reset");
    confirm_attempt(&f, &writer, &id);
    let sent = f.received_prompt("enqueued before failed disable");
    let failure = force_test_kill_child_process_failure(&parked.process, "Claude");
    assert!(
        f.state
            .update_project_engram_settings(&project, Default::default())
            .is_err()
    );
    with_record(&f, |r| {
        assert!(r.engram_mcp_runtime_quarantined);
        assert_eq!(r.active_turn_generation, sent.turn_generation);
    });
    drop(failure);
    f.state
        .prepare_dedicated_runtime_reset_off_lock(&f.session, false)
        .unwrap();
    view(&f, &id, Stage::Unknown);
    assert_eq!(
        f.delivery(&id).unwrap().disposition,
        PromptDeliveryDisposition::Ambiguous
    );
    assert!(f.delivery(&id).unwrap().entry.is_none());
    assert!(f.queue_ids().is_empty());
    assert_eq!(f.delivered_prompts(), 0);
}

#[test]
fn canceling_a_child_stops_its_unsent_nested_result() {
    retire_child(false, Stage::Stopped, false);
}

#[test]
fn detaching_a_child_stops_its_unsent_nested_result() {
    retire_child(true, Stage::Stopped, false);
}

#[test]
fn child_retirement_after_provider_enqueue_does_not_claim_non_delivery() {
    for detach in [false, true] {
        retire_child(detach, Stage::Unknown, false);
        retire_child(detach, Stage::Started, false);
    }
}

pub(super) fn install_outer(f: &Fixture) -> (String, String, String, String) {
    let root = test_session_id(&f.state, Agent::Codex);
    let (nested, leaf) = install_required_review_delegation(&f.state, &f.session);
    mark_delegation_as_unstructured_explorer(&f.state, &nested);
    let outer = {
        let mut inner = f.state.inner.lock().unwrap();
        let id = inner.next_delegation_id();
        let mut parent = inner.delegations[inner.find_delegation_index(&nested).unwrap()].clone();
        parent.id = id.clone();
        parent.parent_session_id = root.clone();
        parent.child_session_id = f.session.clone();
        parent.agent = Agent::Claude;
        parent.cwd = f._root.path().to_string_lossy().into_owned();
        inner
            .session_mut(&f.session)
            .unwrap()
            .session
            .parent_delegation_id = Some(id.clone());
        inner.delegations.push(parent);
        f.state.commit_locked(&mut inner).unwrap();
        id
    };
    (root, outer, nested, leaf)
}

#[test]
fn child_cancel_before_nested_row_ack_survives_restart() {
    retire_child(false, Stage::Stopped, true);
}

#[test]
fn child_detach_before_nested_row_ack_survives_restart() {
    retire_child(true, Stage::Stopped, true);
}

fn retire_child(detach: bool, expected: Stage, queued: bool) {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "nested-cancel");
    let (root, outer, nested, leaf) = install_outer(&f);
    f.state
        .create_delegation_wait(
            &f.session,
            CreateDelegationWaitRequest {
                delegation_ids: vec![nested.clone()],
                mode: DelegationWaitMode::All,
                title: Some("nested result".into()),
            },
        )
        .unwrap();
    if queued {
        with_record(&f, |record| {
            record.session.status = SessionStatus::Active;
            record.active_turn_generation = 1;
            record.active_turn_start_message_count = Some(record.session.messages.len());
        });
    }
    let notify_parent = !detach || queued;
    if notify_parent {
        // Preserve the parent's notification without starting a second runtime.
        f.state
            .inner
            .lock()
            .unwrap()
            .session_mut(&root)
            .unwrap()
            .set_auto_dispatch_blocked(true);
        f.state
            .create_delegation_wait(
                &root,
                CreateDelegationWaitRequest {
                    delegation_ids: vec![outer.clone()],
                    mode: DelegationWaitMode::All,
                    title: Some("outer result".into()),
                },
            )
            .unwrap();
    }
    finish_delegation_child_with_assistant_text(
        &f.state,
        &leaf,
        "## Result\n\nStatus: completed\n\nSummary:\nNested work complete.",
    );
    f.state.refresh_delegation_for_child_session(&leaf).unwrap();
    let id = f.queue_ids()[0].clone();
    let row = writer.take(HeldFence::Durability);
    let state = f.state.clone();
    let old_child = queued.then(|| {
        image(&f)
            .sessions
            .into_iter()
            .find(|s| s.session.id == f.session)
            .unwrap()
    });
    let unsent_id = id.clone();
    let outer_id = outer.clone();
    let parent_id = root.clone();
    let retire = move || {
        if detach {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_delegation_index(&outer).unwrap();
            inner.delegations[index].status = DelegationStatus::Canceled;
            if queued {
                // A terminal refresh can detach the child and consume the parent's
                // wait in the same Cancel. Retry through that same public operation.
                drop(inner);
                let mut disk = state.clone();
                disk.persist_tx = mpsc::channel().0;
                let path = disk.persistence_path.clone();
                disk.persistence_path = Arc::new(path.parent().unwrap().to_path_buf());
                let error = disk
                    .cancel_delegation(&root, &outer)
                    .err()
                    .expect("withdrawal cannot be persisted");
                assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
                disk.persistence_path = path;
                let retried = disk.cancel_delegation(&root, &outer).unwrap();
                assert_eq!(retried.delegation.status, DelegationStatus::Canceled);
                let saved = load_state(disk.persistence_path.as_path())
                    .unwrap()
                    .unwrap();
                let saved_outer = &saved.delegations[saved.find_delegation_index(&outer).unwrap()];
                let child = &saved.sessions[saved
                    .find_session_index(&saved_outer.child_session_id)
                    .unwrap()];
                assert_eq!(saved_outer.status, DelegationStatus::Canceled);
                assert!(child.prompt_deliveries.contains_key(&unsent_id));
                assert!(child.queued_prompts.is_empty());
                assert!(
                    saved
                        .wait_rows
                        .delegations
                        .values()
                        .all(|w| w.parent_session_id != saved_outer.child_session_id)
                );
                let parent = &saved.sessions[saved.find_session_index(&root).unwrap()];
                assert_eq!(parent.queued_prompts.len(), 1);
                assert!(
                    parent.queued_prompts[0]
                        .pending_prompt
                        .text
                        .contains(&outer)
                );
                let repeated = disk.cancel_delegation(&root, &outer).unwrap();
                assert_eq!(retried.revision, repeated.revision);
            } else {
                crate::delegations::detach_terminal_delegation_child_runtime_locked(
                    &mut inner, index,
                );
                state.commit_locked(&mut inner).unwrap();
            }
        } else {
            let response = state.cancel_delegation(&root, &outer).unwrap();
            assert_eq!(response.delegation.status, DelegationStatus::Canceled);
        }
    };
    if queued {
        retire();
    } else if expected != Stage::Stopped {
        confirm_attempt(&f, &writer, &id);
        let sent = f.received_prompt("nested result");
        assert!(sent.text.contains(&nested));
        if expected == Stage::Started {
            f.state.note_prompt_delivery_outcome(
                &f.session,
                Some(sent.turn_generation),
                PromptDeliveryOutcome::Accepted,
            );
        }
        retire();
    } else {
        crate::api::TEST_BEFORE_PROVIDER_SEND.set(Some(Box::new(retire)));
        confirm_attempt(&f, &writer, &id);
    }
    {
        let mut inner = f.state.inner.lock().unwrap();
        let index = inner.find_delegation_index(&outer_id).unwrap();
        for _ in 0..2 {
            crate::delegations::detach_terminal_delegation_child_runtime_locked(&mut inner, index);
        }
        f.state.commit_locked(&mut inner).unwrap();
    }
    if !detach {
        // The root still owns its separate wait on the outer delegation.
        writer.take(HeldFence::Durability).finish(Ok(()));
    }
    row.finish(Ok(()));
    f.state.persist_settlement_lifetime.stop_and_join();
    assert_eq!(f.delivered_prompts(), 0);
    view(&f, &id, expected);
    assert!(f.delivery(&id).unwrap().entry.is_none());
    if let Some(old_child) = old_child {
        // Only the terminal delegation was collected on this tick. The
        // older session row still holds its unsent native queue entry.
        let mut split = image(&f);
        *split
            .sessions
            .iter_mut()
            .find(|s| s.session.id == f.session)
            .unwrap() = old_child;
        if !detach {
            // Production restores the session before loading the delegation
            // catalog. Publish that inventory against the very same split.
            let mut boot = test_app_state();
            boot.persistence_path = f.state.persistence_path.clone();
            crate::persist::persist_state_from_persisted(&boot.persistence_path, &split).unwrap();
            let (loaded, connection) =
                crate::persist::load_state_for_boot(&boot.persistence_path).unwrap();
            drop(connection);
            let loaded = loaded.unwrap();
            assert!(!loaded.delegation_inventory_complete());
            let child = &loaded.sessions[loaded.find_session_index(&f.session).unwrap()];
            assert!(crate::prompt_queue::wait_delivery::unsent(child, &id));
            assert!(child.queued_prompt_durability_holds[&id].acknowledged);
            boot.replace_inner_for_test(loaded);
            boot.load_delegation_inventory_after_listen().unwrap();
            {
                let inner = boot.inner.lock().unwrap();
                assert!(inner.delegation_inventory_complete());
                let child = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
                assert!(child.queued_prompts.is_empty());
                assert_eq!(
                    child.prompt_deliveries[&id].disposition,
                    PromptDeliveryDisposition::Rejected
                );
                assert!(!crate::prompt_queue::wait_delivery::has_workflow_prompt(
                    child
                ));
                let parent = &inner.sessions[inner.find_session_index(&parent_id).unwrap()];
                assert_eq!(parent.queued_prompts.len(), 1);
                assert!(
                    parent.queued_prompts[0]
                        .pending_prompt
                        .text
                        .contains(&outer_id)
                );
            }
            boot.request_recovered_wait_rows();
            boot.dispatch_orphaned_workflow_prompts();
            let inner = boot.inner.lock().unwrap();
            let child = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
            assert_eq!(child.prompt_deliveries[&id].attempt, 0);
            assert!(matches!(child.runtime, SessionRuntime::None));
        }
        let recovered = split.into_inner().unwrap();
        let child = &recovered.sessions[recovered.find_session_index(&f.session).unwrap()];
        assert!(child.queued_prompts.is_empty());
        assert!(child.prompt_deliveries[&id].entry.is_none());
        assert!(!crate::prompt_queue::wait_delivery::has_workflow_prompt(
            child
        ));
    }
    let mut restarted = test_app_state();
    let _restart_writer = DeliveryWriter::attach(&mut restarted);
    *restarted.inner.lock().unwrap() = image(&f).into_inner().unwrap();
    restarted.request_recovered_wait_rows();
    let inner = restarted.inner.lock().unwrap();
    if notify_parent {
        let parent = &inner.sessions[inner.find_session_index(&parent_id).unwrap()];
        assert_eq!(parent.queued_prompts.len(), 1);
        assert!(
            parent.queued_prompts[0]
                .pending_prompt
                .text
                .contains(&outer_id)
        );
    }
    let child = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
    assert!(child.queued_prompts.is_empty());
    assert!(child.prompt_deliveries[&id].entry.is_none());
    let result = inner.delegations[inner.find_delegation_index(&nested).unwrap()]
        .result
        .as_ref()
        .unwrap();
    assert!(
        serde_json::to_string(result)
            .unwrap()
            .contains("Nested work complete")
    );
    assert_eq!(
        inner.delegations[inner.find_delegation_index(&nested).unwrap()].status,
        DelegationStatus::Completed
    );
}

#[test]
fn public_stop_of_pending_wait_removes_only_the_workflow_row_without_scanning_receipts() {
    use crate::prompt_queue::{TEST_RECEIPT_WORK, TEST_WAIT_OUTPUT};
    let measure = |unknown: &[&str]| {
        let mut state = test_app_state();
        let _writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "pending-stop");
        {
            let mut inner = f.state.inner.lock().unwrap();
            let index = inner.find_session_index(&f.session).unwrap();
            seed_unknowns(&mut inner, index, &f.session, unknown, &Default::default());
            sync_pending_prompts(&mut inner.sessions[index]);
            add_running_wait(&f, &mut inner);
            f.state.commit_locked(&mut inner).unwrap();
        }
        let id = f.enqueue_receipted("ordinary Workflow continuation");
        TEST_RECEIPT_WORK.set(0);
        TEST_WAIT_OUTPUT.set(0);
        let stopped = f.state.request_stop_session(&f.session).unwrap();
        let work = TEST_RECEIPT_WORK.get();
        assert_eq!(TEST_WAIT_OUTPUT.get(), unknown.len());
        let retained = stopped
            .session_waits
            .get(&f.session)
            .map(Vec::as_slice)
            .unwrap_or_default();
        assert_eq!(retained.len(), unknown.len());
        assert!(retained.iter().all(|w| w.delivery == Stage::Unknown));
        assert!(queue_paused(&f));
        assert!(f.queue_ids().is_empty());
        assert!(f.delivery(&id).is_none());
        with_record(&f, |record| {
            assert!(record.session.pending_prompts.is_empty());
            assert!(!record.queued_prompt_durability_holds.contains_key(&id));
        });
        work
    };
    assert_eq!(measure(&[]), measure(&["unknown-a", "unknown-b"]));
}

pub(super) fn hold_refused_replacement(
    f: &Fixture,
    writer: &DeliveryWriter,
) -> (u64, Box<PersistFence>) {
    let id = enqueue(f, "retry-me");
    f.state.request_queued_prompt_durability(&f.session, &id);
    writer.take(HeldFence::Durability).finish(Ok(()));
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let turn = f.received_prompt("initial handoff").turn_generation;
    f.state.note_prompt_delivery_outcome(
        &f.session,
        Some(turn),
        PromptDeliveryOutcome::Rejected("pre-send refusal".into()),
    );
    (turn, writer.take(HeldFence::Durability))
}

#[test]
fn human_handoff_and_held_tail_append_preserve_unrelated_receipts() {
    use crate::prompt_queue::TEST_RECEIPT_WORK;
    let measure = |unknown: &[&str]| {
        let mut state = test_app_state();
        state.select_test_scripted_engram_budget_clock();
        let _writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "receipt-work-through-enqueue");
        let copies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let mut inner = f.state.inner.lock().unwrap();
            let index = inner.find_session_index(&f.session).unwrap();
            seed_unknowns(&mut inner, index, &f.session, unknown, &copies);
            sync_pending_prompts(&mut inner.sessions[index]);
            f.state.commit_locked(&mut inner).unwrap();
        }
        let before = f.view();
        assert_eq!(before.len(), unknown.len());
        copies.store(0, Ordering::Relaxed);
        TEST_RECEIPT_WORK.set(0);
        let DispatchTurnResult::DispatchedAfterQueue(dispatch) = f
            .state
            .dispatch_human_turn(
                &f.session,
                SendMessageRequest {
                    text: "ordinary send".into(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .unwrap()
        else {
            panic!("an idle session should dispatch the Human prompt");
        };
        let promotion = TEST_RECEIPT_WORK.replace(0);
        deliver_turn_dispatch(&f.state, dispatch)
            .into_public_result()
            .unwrap();
        let enqueue = TEST_RECEIPT_WORK.get();
        assert!(enqueue > 0);
        assert_eq!(f.received_prompt("ordinary Send").text, "ordinary send");
        assert!(f.queue_ids().is_empty());
        assert_eq!(f.view(), before);
        TEST_RECEIPT_WORK.set(0);
        let id = f.enqueue_receipted("new held tail");
        let append = TEST_RECEIPT_WORK.get();
        assert!(append > 0);
        assert_eq!(copies.load(Ordering::Relaxed), 0);
        let views = f.view();
        assert_eq!(views.len(), before.len() + 1);
        assert_eq!(views[..before.len()], before);
        assert_eq!(views.last().unwrap().prompt_id, id);
        assert_eq!(
            views.last().unwrap().disposition,
            PromptDeliveryDisposition::Pending
        );
        assert_eq!(f.queue_ids(), [id]);
        (promotion, enqueue, append)
    };
    assert_eq!(measure(&[]), measure(&["unknown-a", "unknown-b"]));
}

#[test]
fn human_intake_behind_a_held_replacement_preserves_unrelated_receipts_without_a_scan() {
    use crate::prompt_queue::TEST_RECEIPT_WORK;
    let measure = |unknown: &[&str]| {
        let mut state = test_app_state();
        let writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "held-replacement-intake");
        let copies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let mut inner = f.state.inner.lock().unwrap();
            let index = inner.find_session_index(&f.session).unwrap();
            seed_unknowns(&mut inner, index, &f.session, unknown, &copies);
            sync_pending_prompts(&mut inner.sessions[index]);
            f.state.commit_locked(&mut inner).unwrap();
        }
        let (_, row) = hold_refused_replacement(&f, &writer);
        f.state
            .fail_turn_if_runtime_matches(&f.session, &f.token, "refused")
            .unwrap();
        let replacement = f.queue_ids()[0].clone();
        let proof = nonce(&f, &replacement);
        let before = f.view();
        let mut accepted = None;
        // Call the composer's synchronous entry point on the counter's thread.
        // Include intake, its persistence confirmation and binding the Send.
        copies.store(0, Ordering::Relaxed);
        TEST_RECEIPT_WORK.set(0);
        let result = f
            .state
            .dispatch_human_turn_with_acceptance(
                &f.session,
                SendMessageRequest {
                    text: "behind retry".into(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
                &mut accepted,
            )
            .unwrap();
        let work = TEST_RECEIPT_WORK.get();
        assert_eq!(copies.load(Ordering::Relaxed), 0);
        assert!(matches!(result, DispatchTurnResult::Queued));
        assert_eq!(f.view(), before);
        assert_eq!(f.queue_ids(), [replacement.clone(), accepted.unwrap()]);
        assert_eq!(nonce(&f, &replacement), proof);
        assert_eq!(f.delivery(&replacement).unwrap().attempt, 0);
        assert_eq!(f.delivered_prompts(), 0);
        let snapshot = f.state.snapshot();
        let waits = &snapshot.session_waits[&f.session];
        assert_eq!(
            waits
                .iter()
                .filter(|w| w.delivery == Stage::Unknown)
                .count(),
            unknown.len()
        );
        row.finish(Ok(()));
        writer.take(HeldFence::WriteAhead).finish(Ok(()));
        let report = f.received_prompt("retry authorized by Send");
        assert!(report.text.contains("retry-me"));
        f.state.note_prompt_delivery_outcome(
            &f.session,
            Some(report.turn_generation),
            PromptDeliveryOutcome::Accepted,
        );
        f.state
            .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
            .unwrap();
        assert_eq!(f.received_prompt("confirmed Human").text, "behind retry");
        assert!(f.queue_ids().is_empty());
        assert_eq!(f.delivered_prompts(), 0);
        work
    };
    assert_eq!(measure(&[]), measure(&["unknown-a", "unknown-b"]));
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub(super) enum ReleaseOrder {
    ConfirmFirst,
    CancelBoth,
    CancelFirst,
    Closed,
}

#[tokio::test]
async fn confirmed_send_joins_after_row_ack_before_attempt_capture() {
    use ReleaseOrder::*;
    for order in [ConfirmFirst, CancelBoth, Closed, CancelFirst] {
        retry_replacement(Activation::ReleaseGap(order), false).await;
    }
}

pub(super) async fn exercise_retry(
    f: &Fixture,
    writer: &DeliveryWriter,
    id: &str,
    activation: Activation,
) -> bool {
    match activation {
        Activation::ReleaseGap(order) => {
            confirm_between_row_release_and_attempt(f, writer, id, order)
        }
        Activation::Shutdown(phase) => shutdown_at(f, writer, id, phase).await,
        Activation::RetryAfterCancel { stop } => retry_after_cancel(f, writer, id, stop).await,
        _ => return false,
    }
    true
}

fn park_row_ack(f: &Fixture, id: &str) -> impl FnOnce() + use<> {
    let (released, row_ack) = mpsc::channel();
    let continue_row = phase_sync::ReleaseGateOnDrop::new();
    let gate = continue_row.gate();
    let (state, session, row, proof) = (
        f.state.clone(),
        f.session.clone(),
        id.to_owned(),
        nonce(f, id),
    );
    let ack = std::thread::spawn(move || {
        crate::prompt_queue::TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |phase| {
                if phase == "acknowledged" {
                    released.send(()).unwrap();
                    phase_sync::wait_for_gate(&gate, true);
                }
            }));
        });
        state.settle_queued_prompt_durability(&session, &row, &proof, Ok(()));
    });
    phase_sync::receive(&row_ack, "row ACK before its drain");
    move || {
        continue_row.release();
        ack.join().unwrap();
    }
}

fn confirm_between_row_release_and_attempt(
    f: &Fixture,
    writer: &DeliveryWriter,
    id: &str,
    order: ReleaseOrder,
) {
    let both = order == ReleaseOrder::CancelBoth;
    let canceled = matches!(order, ReleaseOrder::CancelFirst | ReleaseOrder::Closed);
    let first = f.queue_ids()[1].clone();
    let (confirmed, arrived) = mpsc::channel();
    let finish_capture = phase_sync::ReleaseGateOnDrop::new();
    let gate = finish_capture.gate();
    writer.hold_next_human.store(true, Ordering::SeqCst);
    let (state, session) = (f.state.clone(), f.session.clone());
    let send = std::thread::spawn(move || {
        // If confirmation falls through to a separate FIFO lookup, do not
        // let that lookup run until the original drain has promoted.
        let at_fifo = confirmed.clone();
        TEST_HUMAN_BEFORE_FIFO_CAPTURE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                at_fifo.send(false).unwrap();
                phase_sync::wait_for_gate(&gate, true);
            }));
        });
        let mut accepted = None;
        let outcome = state
            .dispatch_human_turn_with_acceptance(
                &session,
                SendMessageRequest {
                    text: "second confirmed".into(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
                &mut accepted,
            )
            .unwrap();
        assert!(matches!(outcome, DispatchTurnResult::Queued));
        confirmed.send(true).unwrap();
        accepted.unwrap()
    });
    let human = writer.take(HeldFence::Human);
    let second = f.queue_ids()[2].clone();
    let finish_row = park_row_ack(f, id);
    if canceled {
        f.state.cancel_queued_prompt(&f.session, &first).unwrap();
    }
    let confirm = || {
        human.finish(Ok(()));
        let joined = phase_sync::receive(&arrived, "confirmed Human before attempt");
        assert_eq!(f.delivery(id).unwrap().attempt, 0);
        joined
    };
    if order == ReleaseOrder::Closed {
        finish_row();
        assert!(!confirm(), "the completed release cannot dispatch H2");
        finish_capture.release();
    } else {
        let joined = confirm();
        finish_row();
        if !joined {
            finish_capture.release();
            send.join().unwrap();
            panic!("H2 took a second drain while the original row release was open: {order:?}");
        }
    }
    let attempt = writer.take(HeldFence::WriteAhead);
    let (state, session, survivor) = (f.state.clone(), f.session.clone(), second.clone());
    crate::api::TEST_BEFORE_PROVIDER_SEND.set(Some(Box::new(move || {
        assert_eq!(send.join().unwrap(), survivor);
        if !canceled {
            state.cancel_queued_prompt(&session, &first).unwrap();
        }
        if both {
            state.cancel_queued_prompt(&session, &survivor).unwrap();
        }
    })));
    let proof = f.delivery(id).unwrap().write_ahead;
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, id, &proof, Ok(()));
    attempt.finish(Ok(()));
    if both {
        let queue = f.queue_ids();
        assert_eq!(queue.len(), 1);
        assert_ne!(queue[0], id);
        writer.take(HeldFence::Durability).finish(Ok(()));
        view(f, &queue[0], Stage::Queued);
    } else {
        assert_eq!(
            f.queue_ids(),
            [second],
            "H2 joined the row before its first attempt"
        );
        let report = f.received_prompt("one report before H2");
        assert!(report.text.contains("retry-me"));
        f.state.note_prompt_delivery_outcome(
            &f.session,
            Some(report.turn_generation),
            PromptDeliveryOutcome::Accepted,
        );
        f.state
            .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
            .unwrap();
        assert_eq!(f.received_prompt("surviving Send").text, "second confirmed");
        assert!(f.queue_ids().is_empty());
    }
    assert_eq!(f.delivered_prompts(), 0);
}

async fn post_queue_action(f: &Fixture, action: &str) {
    let (status, body): (StatusCode, Value) = request_json(
        &app_router(f.state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{}/{action}", f.session))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn explicit_resume_starts_a_revoked_first_report_after_successful_row_ack() {
    revoked_first_report(false, false).await;
    revoked_first_report(true, false).await;
    revoked_first_report(true, true).await;
}

async fn revoked_first_report(selected: bool, history: bool) {
    let mut state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let writer = DeliveryWriter::attach(&mut state);
    let f = Fixture::new(state, "revoked-first-report");
    let retained = history.then(|| {
        let id = enqueue_successor(&f, "earlier unknown");
        with_record(&f, |record| {
            record
                .queued_prompts
                .front_mut()
                .unwrap()
                .promotion_disposition_known = false;
            record.sync_queue_layout();
        });
        id
    });
    let older = enqueue_successor(&f, "older queued prompt");
    let id = enqueue(&f, "first-report");
    let proof = nonce(&f, &id);
    f.state.cancel_queued_prompt(&f.session, &older).unwrap();
    composer_send(&f.state, &f.session, "temporary carrier").await;
    let human = f.queue_ids().last().unwrap().clone();
    post_queue_action(&f, &format!("queued-prompts/{human}/cancel")).await;
    assert!(view(&f, &id, Stage::Queued).get("canResume").is_none());
    let before = f.state.snapshot().session_waits_seq;
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &proof, Ok(()));
    assert!(f.state.snapshot().session_waits_seq > before);
    assert_eq!(view(&f, &id, Stage::Queued)["canResume"], true);
    assert!(!queue_paused(&f));
    let expected = retained.iter().chain([&id]).cloned().collect::<Vec<_>>();
    assert_eq!(f.queue_ids(), expected);
    let receipt = f.delivery(&id).unwrap();
    assert_eq!(receipt.disposition, PromptDeliveryDisposition::Pending);
    assert!(receipt.reason.is_none());
    assert!(
        f.state
            .dispatch_next_queued_turn(&f.session, false)
            .unwrap()
            .is_none()
    );
    assert_eq!(f.delivery(&id).unwrap().attempt, 0);
    assert_eq!(f.delivered_prompts(), 0);
    // Exercise both the legacy bare POST and the exact choice the pane sends.
    if selected {
        let choice = {
            let inner = f.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
            serde_json::json!({
                "origin": "human",
                "humanChoice": {
                    "prompt": record.session.pending_prompts.iter().find(|p| p.id == id).unwrap(),
                    "sessionMutationStamp": record.mutation_stamp
                }
            })
        };
        for expected in [StatusCode::OK, StatusCode::CONFLICT] {
            let (status, body): (StatusCode, Value) = request_json(
                &app_router(f.state.clone()),
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/queue/resume", f.session))
                    .body(Body::from(choice.to_string()))
                    .unwrap(),
            )
            .await;
            assert_eq!(status, expected, "{body}");
        }
    } else {
        post_queue_action(&f, "queue/resume").await;
    }
    assert!(view(&f, &id, Stage::Queued).get("canResume").is_none());
    assert_eq!(f.delivery(&id).unwrap().attempt, 1);
    finish_report_with_history(&f, &writer, &id, "first-report", retained.as_slice());
    assert_eq!(f.delivered_prompts(), 0);
}

#[tokio::test]
async fn explicit_resume_after_last_send_canceled_and_row_failure_starts_once() {
    for stop in [true, false] {
        retry_replacement(Activation::RetryAfterCancel { stop }, false).await;
    }
}

async fn retry_after_cancel(f: &Fixture, writer: &DeliveryWriter, id: &str, stop: bool) {
    let first = nonce(f, id);
    let human = &f.queue_ids()[1];
    post_queue_action(f, &format!("queued-prompts/{human}/cancel")).await;
    f.state.settle_queued_prompt_durability(
        &f.session,
        id,
        &first,
        Err(PersistFenceError::Deadline),
    );
    assert_eq!(view(f, id, Stage::Queued)["canResume"], true);
    // A late success without an operator retry grants nothing.
    f.state
        .settle_queued_prompt_durability(&f.session, id, &first, Ok(()));
    assert!(!queue_paused(f));
    assert_eq!(f.queue_ids(), [id]);
    assert!(
        view(f, id, Stage::Queued)["reason"]
            .as_str()
            .unwrap()
            .contains("Deadline")
    );
    assert_eq!(f.delivery(id).unwrap().attempt, 0);
    assert_eq!(f.delivered_prompts(), 0);

    assert!(
        f.state
            .dispatch_next_queued_turn(&f.session, false)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        nonce(f, id),
        first,
        "an ordinary drain cannot take the revoked row"
    );

    post_queue_action(f, "queue/resume").await;
    let row = writer.take(HeldFence::Durability);
    let current = nonce(f, id);
    assert!(view(f, id, Stage::Queued).get("canResume").is_none());
    assert_ne!(first, current);
    f.state
        .settle_queued_prompt_durability(&f.session, id, &first, Ok(()));
    assert_eq!(f.delivery(id).unwrap().attempt, 0);
    if stop {
        assert_eq!(public_stop(f).await, StatusCode::OK);
    }
    f.state
        .settle_queued_prompt_durability(&f.session, id, &current, Ok(()));
    row.finish(Ok(()));
    if stop {
        view(f, id, Stage::Stopped);
        assert_eq!(f.delivery(id).unwrap().attempt, 0);
    } else {
        assert_eq!(
            f.delivery(id).unwrap().attempt,
            1,
            "one Resume must start the attempt"
        );
        finish_report(f, writer, id, "retry-me");
    }
    assert!(f.queue_ids().is_empty());
    assert_eq!(f.delivered_prompts(), 0);
}

fn finish_report(f: &Fixture, writer: &DeliveryWriter, id: &str, text: &str) {
    finish_report_with_history(f, writer, id, text, &[]);
}

fn finish_report_with_history(
    f: &Fixture,
    writer: &DeliveryWriter,
    id: &str,
    text: &str,
    retained: &[String],
) {
    let attempt = writer.take(HeldFence::WriteAhead);
    let write = f.delivery(id).unwrap().write_ahead;
    f.state
        .settle_prompt_delivery_write_ahead(&f.session, id, &write, Ok(()));
    attempt.finish(Ok(()));
    assert_eq!(
        f.queue_ids(),
        retained,
        "only the authorized report must leave the queue"
    );
    let report = f.received_prompt("authorized report");
    assert!(report.text.contains(text));
    f.state.note_prompt_delivery_outcome(
        &f.session,
        Some(report.turn_generation),
        PromptDeliveryOutcome::Accepted,
    );
    view(f, id, Stage::Started);
    assert_eq!(f.delivery(id).unwrap().attempt, 1);
}

#[tokio::test]
async fn producer_grant_survives_a_competing_send_canceled_before_attempt_ack() {
    for (human_first, stop) in [(false, false), (true, true), (true, false)] {
        let mut state = test_app_state();
        state.select_test_scripted_engram_budget_clock();
        let writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "producer-grant");
        let id = enqueue(&f, "independent-result");
        let release = park_row_ack(&f, &id);
        if human_first {
            composer_send(&f.state, &f.session, "competing human").await;
            release();
        } else {
            release();
            composer_send(&f.state, &f.session, "competing human").await;
        }
        let human = &f.queue_ids()[1];
        let receipt = f.delivery(&id).unwrap();
        assert_eq!(receipt.attempt, 1);
        post_queue_action(&f, &format!("queued-prompts/{human}/cancel")).await;
        assert_eq!(f.queue_ids(), [id.clone()]);
        assert_eq!(f.delivery(&id).unwrap().write_ahead, receipt.write_ahead);
        assert_eq!(f.delivered_prompts(), 0);
        if stop {
            let attempt = writer.take(HeldFence::WriteAhead);
            assert_eq!(public_stop(&f).await, StatusCode::OK);
            f.state.settle_prompt_delivery_write_ahead(
                &f.session,
                &id,
                &receipt.write_ahead,
                Ok(()),
            );
            attempt.finish(Ok(()));
            view(&f, &id, Stage::Stopped);
        } else {
            finish_report(&f, &writer, &id, "independent-result");
        }
        assert!(f.queue_ids().is_empty());
        assert_eq!(f.delivered_prompts(), 0);
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub(super) enum Shutdown {
    BeforeRow,
    FailedRow,
    Released,
    BeforeAttemptAck,
    FailedAttempt,
    Promoted,
    Survivor,
}

#[tokio::test]
async fn shutdown_after_last_send_canceled_preserves_a_passive_retry_across_boot() {
    for phase in [Shutdown::Promoted, Shutdown::Survivor] {
        retry_replacement(Activation::Shutdown(phase), false).await;
    }
}

#[tokio::test]
async fn last_send_canceled_during_row_write_stays_passive_across_boot() {
    for phase in [Shutdown::BeforeRow, Shutdown::FailedRow] {
        retry_replacement(Activation::Shutdown(phase), false).await;
    }
}

#[tokio::test]
async fn last_send_canceled_during_row_release_stays_passive_across_boot() {
    retry_replacement(Activation::Shutdown(Shutdown::Released), false).await;
}

#[tokio::test]
async fn last_send_canceled_during_attempt_write_stays_passive_across_boot() {
    for phase in [Shutdown::BeforeAttemptAck, Shutdown::FailedAttempt] {
        retry_replacement(Activation::Shutdown(phase), false).await;
    }
}

fn shutdown_before_promotion(f: &Fixture, writer: &DeliveryWriter, id: &str, phase: Shutdown) {
    use Shutdown::*;
    let carrier = f.queue_ids()[1].clone();
    let row = nonce(f, id);
    let cancel = || f.state.cancel_queued_prompt(&f.session, &carrier).unwrap();
    let outcome = |failed| {
        if failed {
            Err(PersistFenceError::Deadline)
        } else {
            Ok(())
        }
    };
    match phase {
        BeforeRow | FailedRow => {
            cancel();
            f.state.settle_queued_prompt_durability(
                &f.session,
                id,
                &row,
                outcome(phase == FailedRow),
            );
        }
        Released => {
            let (state, session, first) = (f.state.clone(), f.session.clone(), carrier.clone());
            crate::prompt_queue::TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
                *slot.borrow_mut() = Some(Arc::new(move |boundary| {
                    if boundary == "acknowledged" {
                        state.cancel_queued_prompt(&session, &first).unwrap();
                    }
                }));
            });
            f.state
                .settle_queued_prompt_durability(&f.session, id, &row, Ok(()));
            crate::prompt_queue::TEST_QUEUED_PROMPT_SETTLEMENT
                .with(|slot| slot.borrow_mut().take());
        }
        BeforeAttemptAck | FailedAttempt => {
            f.state
                .settle_queued_prompt_durability(&f.session, id, &row, Ok(()));
            let attempt = writer.take(HeldFence::WriteAhead);
            cancel();
            let write = f.delivery(id).unwrap().write_ahead;
            f.state.settle_prompt_delivery_write_ahead(
                &f.session,
                id,
                &write,
                outcome(phase == FailedAttempt),
            );
            attempt.finish(Ok(()));
        }
        _ => unreachable!(),
    }
    f.state.trigger_shutdown_signal();
    assert_eq!(f.queue_ids(), [id]);
    assert_eq!(
        f.delivery(id).unwrap().disposition,
        PromptDeliveryDisposition::Pending
    );
}

fn prepare_native_handoff(
    f: &Fixture,
    writer: &DeliveryWriter,
    id: &str,
) -> (crate::turn::StartedQueuedTurn, Box<PersistFence>) {
    f.state
        .settle_queued_prompt_durability(&f.session, id, &nonce(f, id), Ok(()));
    let attempt = writer.take(HeldFence::WriteAhead);
    with_record(f, |record| {
        record
            .prompt_deliveries
            .get_mut(id)
            .unwrap()
            .write_ahead_acknowledged = true;
    });
    let prepared = f
        .state
        .dispatch_next_queued_turn_with_prompt(&f.session, false)
        .unwrap()
        .unwrap();
    assert_eq!(prepared.queued.pending_prompt.id, id);
    (prepared, attempt)
}

#[test]
fn runtime_exit_commit_error_leaves_the_unsent_replacement_held_on_fence_refusal() {
    let mut state = test_app_state();
    let writer = DeliveryWriter::attach(&mut state);
    let mut f = Fixture::new(state, "exit-commit-error");
    let id = enqueue(&f, "before-enqueue");
    let successor = f.enqueue_receipted("ordinary successor");
    let (prepared, attempt) = prepare_native_handoff(&f, &writer, &id);
    f.state.shutdown_persist_blocking();
    drop(writer);
    f.state.persistence_path = Arc::new(f._root.path().to_path_buf());
    f.state
        .handle_runtime_exit_if_matches(&f.session, &f.token, Some("exit"))
        .expect_err("runtime exit must report the failed commit");
    attempt.finish(Ok(()));
    assert!(matches!(
        f.state.deliver_queued_turn_dispatch(prepared),
        TurnDispatchDeliveryOutcome::Superseded
    ));
    let queue = f.queue_ids();
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[1], successor);
    assert_ne!(queue[0], id);
    let replacement = &queue[0];
    let proof = nonce(&f, replacement);
    f.state
        .settle_queued_prompt_durability(&f.session, replacement, &proof, Ok(()));
    let inner = f.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
    assert!(record.orchestrator_auto_dispatch_blocked);
    let hold = &record.queued_prompt_durability_holds[replacement];
    assert_eq!(hold.failure.as_deref(), Some("WorkerStopped"));
    assert!(!hold.acknowledged);
    assert_eq!(record.prompt_deliveries[replacement].attempt, 0);
    assert_eq!(
        record.prompt_deliveries[&id].disposition,
        PromptDeliveryDisposition::Rejected
    );
    drop(inner);
    assert_eq!(f.queue_ids(), queue);
    assert_eq!(f.delivered_prompts(), 0);
}

async fn shutdown_after_promotion(f: &Fixture, writer: &DeliveryWriter, id: &str, keep: bool) {
    let carrier = f.queue_ids()[1].clone();
    if keep {
        composer_send(&f.state, &f.session, "surviving H2").await;
    }
    let (prepared, attempt) = prepare_native_handoff(f, writer, id);
    f.state.cancel_queued_prompt(&f.session, &carrier).unwrap();
    with_record(f, |r| {
        assert_eq!(
            r.native_handoff_invalidated(r.active_turn_generation),
            !keep
        )
    });
    f.state.trigger_shutdown_signal();
    assert!(matches!(
        f.state.deliver_queued_turn_dispatch(prepared),
        TurnDispatchDeliveryOutcome::Held { .. }
    ));
    attempt.finish(Ok(()));
}

async fn shutdown_at(f: &Fixture, writer: &DeliveryWriter, id: &str, phase: Shutdown) {
    let keep = phase == Shutdown::Survivor;
    let resume = matches!(phase, Shutdown::FailedRow | Shutdown::FailedAttempt);
    if matches!(phase, Shutdown::Promoted | Shutdown::Survivor) {
        shutdown_after_promotion(f, writer, id, keep).await;
    } else {
        shutdown_before_promotion(f, writer, id, phase);
    }
    assert_eq!(f.delivered_prompts(), 0);
    let mut saved = image(f);
    for boot in 0..2 {
        let mut state = test_app_state();
        state.select_test_scripted_engram_budget_clock();
        let boot_writer = DeliveryWriter::attach(&mut state);
        let mut inner =
            serde_json::from_slice::<PersistedState>(&serde_json::to_vec(&saved).unwrap())
                .unwrap()
                .into_inner()
                .unwrap();
        crate::prompt_queue::wait_delivery::recover(&mut inner);
        *state.inner.lock().unwrap() = inner;
        state.resume_ready_named_root_continuations_after_boot();
        state.request_recovered_wait_rows();
        state.dispatch_orphaned_workflow_prompts();
        let (token, runtime_input, prompts) =
            install_test_claude_runtime(&state, &f.session, "reboot");
        let host = Fixture {
            state,
            session: f.session.clone(),
            token,
            runtime_input,
            prompts,
            _root: TestTempRoot::create("reboot-carriers"),
        };
        assert_eq!(host.queue_ids()[0], id);
        assert!(!queue_paused(&host));
        if !keep {
            assert_eq!(
                host.delivery(id).unwrap().disposition,
                PromptDeliveryDisposition::Pending,
                "boot must not turn a canceled carrier into an automatic wake at {phase:?}"
            );
            assert_eq!(host.queue_ids().len(), 1);
            view(&host, id, Stage::Queued);
            saved = image(&host);
            if boot == 0 {
                assert_eq!(public_stop(&host).await, StatusCode::OK);
                view(&host, id, Stage::Stopped);
                continue;
            }
            if resume {
                host.state.resume_session_queue(&host.session).unwrap();
            } else {
                composer_send(&host.state, &host.session, "fresh after restart").await;
            }
        }
        let proof = boot_writer.take(HeldFence::WriteAhead);
        let write = host.delivery(id).unwrap().write_ahead;
        host.state
            .settle_prompt_delivery_write_ahead(&host.session, id, &write, Ok(()));
        proof.finish(Ok(()));
        assert_eq!(host.queue_ids().len(), usize::from(!resume));
        let report = host.received_prompt("authorized retry after restart");
        assert!(report.text.contains("retry-me"));
        host.state.note_prompt_delivery_outcome(
            &host.session,
            Some(report.turn_generation),
            PromptDeliveryOutcome::Accepted,
        );
        host.state
            .finish_turn_ok_if_runtime_matches(&host.session, &host.token)
            .unwrap();
        if !resume {
            assert_eq!(
                host.received_prompt("surviving Send after retry").text,
                if keep {
                    "surviving H2"
                } else {
                    "fresh after restart"
                }
            );
        }
        assert!(host.queue_ids().is_empty());
        assert_eq!(host.delivered_prompts(), 0);
        break;
    }
}

// A real populated job exercises the dedicated cleanup guard. The locked
// process-only fixture above cannot enter this Windows branch.
#[cfg(windows)]
#[tokio::test]
async fn quarantined_wait_retries_only_its_own_unconfirmed_claude_job() {
    use crate::host::command::Command;
    use std::process::Stdio;
    for (stop, cancel_head, poison_cleanup) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let mut state = test_app_state();
        state.select_test_scripted_engram_budget_clock();
        let writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "job-quarantine");
        let project = install_claude_descriptor(&f);
        let mut command = Command::new("cmd");
        command
            .args(["/D", "/C", "set /p fixture_blocked="])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut job =
            crate::runtime::process_tree::spawn_dedicated_runtime(&mut command, "Claude").unwrap();
        job.launch_guard.resume(&job.process, &job.tree).unwrap();
        with_record(&f, |record| {
            let SessionRuntime::Claude(handle) = &mut record.runtime else {
                unreachable!()
            };
            handle.process = job.process.clone();
            handle.process_tree = Some(job.tree.clone());
            record.register_dedicated_runtime();
        });
        let (id, batch, turn) = defer_for_revocation(&f, &writer, project);
        job.tree.termination_failures.store(2, Ordering::SeqCst);
        let shutdown = f
            .state
            .shutdown_revoked_engram_mcp_runtimes(batch, "disable Claude descriptor");
        assert!(shutdown.shutdowns[0].retain_runtime_for_retry);
        if poison_cleanup {
            // Unwinding after a failed shutdown must preserve the exact
            // attempt for both the revocation finalizer and the later retry.
            let tree = &job.tree;
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = tree.cleanup.lock().unwrap();
                panic!("poison the unconfirmed job cleanup mutex");
            }));
            assert!(unwound.is_err() && tree.cleanup.is_poisoned());
        }
        let outcome = f.state.finalize_revoked_engram_mcp_runtimes(shutdown);
        assert_eq!(outcome.failures.len(), 1);
        assert!(job.tree.cleanup_failure().is_some());
        assert!(!job.tree.has_exited().unwrap());
        assert!(f.delivery(&id).unwrap().entry.is_some());
        if stop {
            f.state.stop_session(&f.session).unwrap();
            view(&f, &id, Stage::Stopped);
            assert!(f.queue_ids().is_empty());
        } else {
            with_record(&f, |record| {
                assert!(record.revoked_wait_retry(&f.token).is_some());
                assert!(
                    record
                        .revoked_wait_retry(&RuntimeToken::Claude("different".into()))
                        .is_none()
                );
            });
            assert!(
                f.state
                    .prepare_dedicated_runtime_reset_off_lock(&f.session, false)
                    .is_err()
            );
            assert!(!job.tree.has_exited().unwrap());
            // An exit for a different runtime grants no cleanup or replay.
            f.state
                .handle_runtime_exit_if_matches(
                    &f.session,
                    &RuntimeToken::Claude("different".into()),
                    None,
                )
                .unwrap();
            job.tree.termination_failures.store(1, Ordering::SeqCst);
            composer_send(&f.state, &f.session, "first successor").await;
            assert_eq!(
                job.tree.termination_failures.load(Ordering::SeqCst),
                0,
                "explicit Send attempted cleanup of its own unconfirmed job"
            );
            assert!(!job.tree.has_exited().unwrap());
            with_record(&f, |r| {
                assert!(r.engram_mcp_runtime_quarantined && r.runtime_reset_required);
                assert!(r.runtime.matches_runtime_token(&f.token));
                assert_eq!(r.active_turn_generation, turn);
                assert_eq!(r.queued_prompts.len(), 1);
                assert!(r.prompt_deliveries[&id].entry.is_some());
            });
            let cancel = cancel_head.then(|| {
                let (claimed_tx, claimed_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                *job.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
                    claimed_tx,
                    release_rx,
                });
                let state = f.state.clone();
                let session = f.session.clone();
                let head = f.queue_ids()[0].clone();
                std::thread::spawn(move || {
                    phase_sync::receive(&claimed_rx, "exact revoked job retry");
                    state.cancel_queued_prompt(&session, &head).unwrap();
                    release_tx.send(()).unwrap();
                })
            });
            composer_send(&f.state, &f.session, "second successor").await;
            if let Some(cancel) = cancel {
                cancel.join().unwrap();
            }
            assert!(job.tree.is_confirmed());
            let queue = f.queue_ids();
            assert_eq!(queue.len(), if cancel_head { 2 } else { 3 });
            assert_ne!(queue[0], id);
            writer.take(HeldFence::Durability).finish(Ok(()));
            f.state.persist_settlement_lifetime.stop_and_join();
            view(&f, &queue[0], Stage::Queued);
            assert_eq!(f.delivery(&queue[0]).unwrap().attempt, 0);
            with_record(&f, |r| {
                if !cancel_head {
                    assert_eq!(r.queued_prompts[1].pending_prompt.text, "first successor");
                }
                assert_eq!(
                    r.queued_prompts.back().unwrap().pending_prompt.text,
                    "second successor"
                );
                assert!(!r.engram_mcp_runtime_quarantined);
                assert!(matches!(r.runtime, SessionRuntime::None));
                if cancel_head {
                    assert!(r.runtime_reset_required);
                    assert!(r.orchestrator_auto_dispatch_blocked);
                }
                assert_eq!(r.active_turn_generation, turn);
            });
        }
        assert!(job.tree.is_confirmed() && job.tree.has_exited().unwrap());
        assert_eq!(f.delivered_prompts(), 0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DeferredStop {
    TurnFirst,
    RowFirst,
    RowDuringStop,
    RowBeforeStop,
    NoSend,
    Cancel,
    Pause,
    ChangedIntent,
    LaterStop,
    Success,
}

#[tokio::test]
async fn failed_workflow_stop_keeps_the_confirmed_send_on_a_deferred_gemini_report() {
    use DeferredStop::*;
    for case in [TurnFirst, RowFirst, RowDuringStop, RowBeforeStop] {
        deferred_gemini_stop(case).await;
    }
}

#[tokio::test]
async fn workflow_stop_cannot_grant_or_revive_a_send_on_a_deferred_gemini_report() {
    use DeferredStop::*;
    for case in [NoSend, Cancel, Pause, ChangedIntent, LaterStop, Success] {
        deferred_gemini_stop(case).await;
    }
}

async fn deferred_gemini_stop(case: DeferredStop) {
    use DeferredStop::*;
    let mut state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let writer = DeliveryWriter::attach(&mut state);
    let mut f = Fixture::new(state, "deferred-gemini");
    let parked = phase_sync::ParkedProcess::spawn();
    let (handle, commands) = test_acp_runtime_handle_with_process(
        AcpAgent::Gemini,
        "deferred-gemini",
        parked.process.clone(),
    );
    f.token = RuntimeToken::Acp(handle.runtime_id.clone());
    with_record(&f, |r| {
        r.runtime = SessionRuntime::Acp(handle);
        r.session.agent = Agent::Gemini;
        r.session.model = "gemini-pro".into();
        r.session.claude_approval_mode = None;
        r.session.claude_effort = None;
    });
    let first = enqueue(&f, "deferred-result");
    confirm_attempt(&f, &writer, &first);
    assert!(
        matches!(phase_sync::receive(&commands, "Gemini received initial prompt"),
        AcpRuntimeCommand::Prompt(cmd) if cmd.prompt.contains("deferred-result"))
    );
    // The ACP writer reports a pre-prompt rejection and only then fails the
    // turn. The replacement and its new row proof exist between those calls.
    let turn = f.delivery(&first).unwrap().turn_generation.unwrap();
    f.state.note_prompt_delivery_outcome(
        &f.session,
        Some(turn),
        PromptDeliveryOutcome::Rejected("Gemini deferred before writing".into()),
    );
    let row = writer.take(HeldFence::Durability);
    let id = f.queue_ids()[0].clone();
    let proof = nonce(&f, &id);
    let ack = || {
        f.state
            .settle_queued_prompt_durability(&f.session, &id, &proof, Ok(()))
    };
    if case != NoSend {
        composer_send(&f.state, &f.session, "after deferral").await;
        assert_eq!(f.queue_ids().len(), 2);
    }
    if case == RowBeforeStop {
        ack();
    }
    install_workflow(&f);
    let failure = (case != Success)
        .then(|| force_test_kill_child_process_failure(&parked.process, AcpAgent::Gemini.label()));
    let gate = install_test_stop_fence_gate(&f.state, &f.session);
    let state = f.state.clone();
    let worker = std::thread::spawn(move || state.stop_orchestrator_instance("workflow"));
    gate.wait_until_claimed();
    match case {
        RowDuringStop => ack(),
        Cancel => f
            .state
            .cancel_queued_prompt(&f.session, &f.queue_ids()[1])
            .map(|_| ())
            .unwrap(),
        ChangedIntent => with_record(&f, |r| r.queued_prompts[1].pending_prompt.text.push('!')),
        Pause => {
            f.set_paused(true);
            f.set_paused(false);
        }
        _ => {}
    }
    gate.release();
    assert_eq!(worker.join().unwrap().is_ok(), case == Success, "{case:?}");
    drop(failure);
    if case == RowFirst {
        ack();
    }
    assert_eq!(f.delivery(&id).unwrap().attempt, 0);
    if case == LaterStop {
        with_record(&f, |r| {
            r.claim_runtime_stop(
                crate::state::RuntimeStopOwnerKind::UserStop,
                f.token.clone(),
            );
            r.clear_runtime_stop();
        });
    }
    f.state
        .fail_turn_if_runtime_matches(&f.session, &f.token, "Gemini deferred")
        .unwrap();
    ack();
    row.finish(Ok(()));
    let receipt = f.delivery(&id).unwrap();
    let authorized = matches!(case, TurnFirst | RowFirst | RowDuringStop | RowBeforeStop);
    assert_eq!(receipt.attempt, u32::from(authorized), "{case:?}");
    if authorized {
        let attempt = writer.take(HeldFence::WriteAhead);
        f.state
            .settle_prompt_delivery_write_ahead(&f.session, &id, &receipt.write_ahead, Ok(()));
        attempt.finish(Ok(()));
        assert!(matches!(phase_sync::receive(&commands, "report first"),
            AcpRuntimeCommand::Prompt(cmd) if cmd.prompt.contains("deferred-result")));
        f.state.note_prompt_delivery_outcome(
            &f.session,
            f.delivery(&id).unwrap().turn_generation,
            PromptDeliveryOutcome::Accepted,
        );
        view(&f, &id, Stage::Started);
        f.state
            .finish_turn_ok_if_runtime_matches(&f.session, &f.token)
            .unwrap();
        assert!(matches!(phase_sync::receive(&commands, "Human second"),
            AcpRuntimeCommand::Prompt(cmd) if cmd.prompt.contains("after deferral")));
        assert!(f.queue_ids().is_empty());
    } else if case == Success {
        view(&f, &id, Stage::Stopped);
    } else {
        assert_eq!(f.queue_ids()[0], id);
        view(&f, &id, Stage::Queued);
    }
    assert!(
        commands
            .try_iter()
            .all(|cmd| !matches!(cmd, AcpRuntimeCommand::Prompt(_)))
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum StopWrite {
    CommitFailure,
    ProofFailure,
    Confirmed,
    NewRuntime,
    NewTurn,
    NewStop,
    NewIdleStop,
    Delete,
    CleanupFailure,
}

#[test]
fn public_stop_reports_a_failed_final_commit_after_interruption() {
    running_stop(StopWrite::CommitFailure);
}

#[test]
fn public_stop_reports_unconfirmed_wait_withdrawal_after_interruption() {
    running_stop(StopWrite::ProofFailure);
}

#[test]
fn public_stop_finishes_only_its_own_interruption() {
    for case in [
        StopWrite::Confirmed,
        StopWrite::NewRuntime,
        StopWrite::NewTurn,
        StopWrite::NewStop,
        StopWrite::NewIdleStop,
    ] {
        running_stop(case);
    }
}

fn running_stop(case: StopWrite) {
    run_stop_worker(case, false);
}

#[test]
fn public_stop_transferred_to_revocation_finishes_once() {
    run_stop_worker(StopWrite::Confirmed, true);
}

#[test]
fn public_stop_transferred_to_revocation_reports_a_failed_commit() {
    run_stop_worker(StopWrite::CommitFailure, true);
}

#[test]
fn public_stop_transferred_to_revocation_reports_an_unconfirmed_withdrawal() {
    run_stop_worker(StopWrite::ProofFailure, true);
}

#[test]
fn public_stop_transferred_to_revocation_quarantines_unconfirmed_cleanup() {
    run_stop_worker(StopWrite::CleanupFailure, true);
}

#[test]
fn public_stop_transferred_to_revocation_ignores_a_superseded_proof() {
    use StopWrite::*;
    for case in [NewRuntime, NewTurn, NewStop, NewIdleStop, Delete] {
        run_stop_worker(case, true);
    }
}

// Supersede the transferred claim before the finalizer retakes the lock.
// Ordinary revocation can reclaim a fence, a transferred public Stop cannot.
#[test]
fn transferred_stop_never_reclaims_a_superseded_revocation() {
    use StopWrite::*;
    for case in [NewTurn, NewRuntime, NewStop, Delete] {
        let mut state = test_app_state();
        let _writer = DeliveryWriter::attach(&mut state);
        let f = Fixture::new(state, "stale-stop-transfer");
        with_record(&f, |r| r.session.status = SessionStatus::Active);
        let id = enqueue(&f, "held-across-transfer");
        let options = StopSessionOptions::default();
        let claim = f
            .state
            .begin_requested_stop_session(&f.session, &options)
            .unwrap()
            .1
            .unwrap();
        let target = {
            let mut inner = f.state.inner.lock().unwrap();
            let index = inner.find_session_index(&f.session).unwrap();
            inner.sessions[index].engram_mcp_revocation_pending = true;
            take_pending_engram_mcp_revocation_after_stop_failure_locked(
                &mut inner,
                index,
                claim.owner_generation,
                options,
                Some(&claim),
            )
            .unwrap()
        };
        let owner = with_record(&f, |r| {
            match case {
                NewTurn => r.active_turn_generation += 1,
                NewRuntime => {
                    r.runtime = SessionRuntime::Claude(test_claude_runtime_handle("replacement").0)
                }
                NewStop => {
                    r.claim_runtime_stop(
                        crate::state::RuntimeStopOwnerKind::UserStop,
                        f.token.clone(),
                    );
                }
                Delete => r.engram.observation_delete_requested = true,
                _ => unreachable!(),
            }
            r.runtime_stop_owner.clone()
        });
        let revision = f.state.inner.lock().unwrap().revision;
        let outcome = f
            .state
            .finish_revoked_engram_mcp_runtime_if_matches(&target, false, false, None);
        assert!(outcome.completion.is_none(), "{case:?}");
        let inner = f.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
        assert_eq!(record.runtime_stop_owner, owner);
        assert_eq!(inner.revision, revision);
        assert_eq!(record.queued_prompts.front().unwrap().pending_prompt.id, id);
        assert_eq!(f.delivered_prompts(), 0);
    }
}

fn run_stop_worker(case: StopWrite, revoke: bool) {
    use StopWrite::*;
    let mut state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let writer = DeliveryWriter::controlled(&mut state, true);
    let mut f = Fixture::new(state, "public-stop-finalization");
    let parked = phase_sync::ParkedProcess::spawn();
    with_record(&f, |r| {
        let SessionRuntime::Claude(handle) = &mut r.runtime else {
            unreachable!()
        };
        handle.process = parked.process.clone();
    });
    hand_off_through_held_fences(&f, &writer, "active turn");
    let turn = f.received_prompt("active turn").turn_generation;
    f.state
        .note_prompt_delivery_outcome(&f.session, Some(turn), PromptDeliveryOutcome::Accepted);
    let project = revoke.then(|| install_claude_descriptor(&f));
    let failure = revoke.then(|| {
        if case == CleanupFailure {
            force_test_kill_child_process_failure(&parked.process, "Claude")
        } else {
            force_test_kill_child_process_failure_once(&parked.process, "Claude")
        }
    });
    let id = enqueue(&f, "held-at-stop");
    let proof = nonce(&f, &id);
    let gate = install_test_stop_fence_gate(&f.state, &f.session);
    let (tx, done) = mpsc::channel();
    TEST_STOP_WORKER_DONE.set(Some(tx));
    if case == CommitFailure {
        // Disconnect after the claim. A directory rejects the fallback write.
        f.state.persistence_path = Arc::new(f._root.path().to_path_buf());
    }
    let response = f.state.request_stop_session(&f.session).unwrap();
    assert_eq!(
        response
            .sessions
            .iter()
            .find(|s| s.id == f.session)
            .unwrap()
            .status,
        SessionStatus::Stopping
    );
    gate.wait_until_claimed();
    let claim_generation = if let Some(project) = project.as_deref() {
        let error = f
            .state
            .update_project_engram_settings(project, Default::default())
            .err()
            .expect("revocation waits behind public Stop");
        assert_eq!(error.status, StatusCode::CONFLICT);
        Some(with_record(&f, |r| {
            assert!(r.engram_mcp_revocation_pending);
            assert!(r.runtime_stop_in_progress);
            r.runtime_stop_generation
        }))
    } else {
        None
    };
    let claim = image(&f);
    let mut events = f.state.subscribe_events();
    let mut writer = Some(writer);
    if case == CommitFailure {
        drop(writer.take());
    }
    gate.release();
    let superseded = matches!(case, NewRuntime | NewTurn | NewStop | NewIdleStop | Delete);
    let mut newer_revision = None;
    let mut status_at_release = None;
    if let Some(writer) = &writer {
        let fence = writer.take(HeldFence::Withdrawal);
        if let Some(generation) = claim_generation {
            let inner = f.state.inner.lock().unwrap();
            let r = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
            assert_eq!(r.runtime_stop_generation, generation + 1);
            assert!(r.runtime_stop_owner.is_none() && !r.runtime_stop_in_progress);
            assert!(!r.engram_mcp_revocation_pending);
            status_at_release = Some(r.session.status.clone());
        }
        if superseded {
            // Even an Idle session can have a different runtime, a later
            // completed turn, or a more recent Stop when the proof returns.
            with_record(&f, |r| {
                match case {
                    NewRuntime => {
                        r.runtime =
                            SessionRuntime::Claude(test_claude_runtime_handle("new-runtime").0)
                    }
                    NewTurn => r.active_turn_generation += 1,
                    Delete => r.engram.observation_delete_requested = true,
                    NewIdleStop => r.pause_queue_for_operator_stop(),
                    NewStop => {
                        r.claim_missing_runtime_stop(crate::state::RuntimeStopOwnerKind::UserStop);
                        r.clear_runtime_stop();
                    }
                    _ => unreachable!(),
                }
                r.session.preview = "new owner".into();
            });
            newer_revision = Some(f.state.snapshot().revision);
        }
        fence.finish(if matches!(case, Confirmed | CleanupFailure) {
            Ok(())
        } else {
            Err(PersistFenceError::Deadline)
        });
    }
    phase_sync::receive(&done, "public Stop worker and error handling finished");
    drop(failure);
    assert_ne!(
        status_at_release,
        Some(SessionStatus::Stopping),
        "orphaned Stop"
    );
    if case == Delete {
        let inner = f.state.inner.lock().unwrap();
        let r = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
        assert!(r.engram.observation_delete_requested);
        assert_eq!(r.session.preview, "new owner");
        assert_eq!(Some(inner.revision), newer_revision);
        return;
    }
    f.state
        .settle_queued_prompt_durability(&f.session, &id, &proof, Ok(()));
    assert!(queue_paused(&f));
    assert!(f.queue_ids().is_empty());
    assert_eq!(f.delivery(&id).unwrap().attempt, 0);
    assert_eq!(f.delivered_prompts(), 0);
    let snapshot = f.state.snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|s| s.id == f.session)
        .unwrap();
    if let Some(revision) = newer_revision {
        assert_eq!(snapshot.revision, revision, "{case:?}");
        assert_eq!(session.preview, "new owner");
        return;
    }
    if case == CleanupFailure {
        assert_eq!(session.status, SessionStatus::Error);
        assert!(session.preview.contains("Engram MCP"));
        view(&f, &id, Stage::Stopped);
        with_record(&f, |r| {
            assert!(r.engram_mcp_runtime_quarantined && r.runtime_reset_required);
            assert!(r.runtime.matches_runtime_token(&f.token));
            assert!(
                matches!(r.session.messages.last(), Some(Message::Text { text, .. })
                if text.contains("could not be stopped cleanly"))
            );
        });
        // Stop already withdrew the report. An explicit edit of the disabled
        // project's settings retries cleanup without starting a new turn.
        let edit = crate::engram::host_adapter::EngramProjectSettings {
            deadline_ms: Some(987),
            ..Default::default()
        };
        f.state
            .update_project_engram_settings(project.as_deref().unwrap(), edit)
            .unwrap();
        with_record(&f, |r| {
            assert!(matches!(r.runtime, SessionRuntime::None));
            assert!(!r.engram_mcp_runtime_quarantined);
            assert!(r.runtime_stop_owner.is_none() && !r.runtime_stop_in_progress);
            assert!(r.orchestrator_auto_dispatch_blocked);
        });
        phase_sync::process_exit(
            &parked.process,
            "explicit retry reaped the quarantined runtime",
        );
        view(&f, &id, Stage::Stopped);
        assert_eq!(f.delivered_prompts(), 0);
        return;
    }
    if case == Confirmed {
        assert_eq!(session.status, SessionStatus::Idle);
    } else {
        assert_eq!(session.status, SessionStatus::Error, "{case:?}");
        let preview = session.preview.to_lowercase();
        assert!(preview.contains("unconfirmed"), "{preview}");
        assert!(
            preview.contains(if case == CommitFailure {
                "commit"
            } else {
                "withdrawal"
            }),
            "{preview}"
        );
    }
    let published: StateResponse = std::iter::from_fn(|| events.try_recv().ok())
        .map(|json| serde_json::from_str(&json).unwrap())
        .last()
        .expect("Stop published a final state");
    let visible = published
        .sessions
        .iter()
        .find(|s| s.id == f.session)
        .unwrap();
    assert_eq!(published.revision, snapshot.revision);
    assert_eq!(visible.status, session.status);
    assert_eq!(visible.preview, session.preview);
    {
        let inner = f.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
        assert!(matches!(record.runtime, SessionRuntime::None));
        assert!(!record.runtime_stop_in_progress);
        assert!(record.runtime_stop_owner.is_none());
        if let Some(generation) = claim_generation {
            assert_eq!(record.runtime_stop_generation, generation + 1);
            assert!(!record.engram_mcp_revocation_pending);
            assert_eq!(
                record
                    .session
                    .messages
                    .iter()
                    .filter(
                        |m| matches!(m, Message::Text {text, ..} if text.contains("unconfirmed"))
                    )
                    .count(),
                usize::from(case != Confirmed)
            );
        }
        if case != Confirmed {
            assert!(matches!(record.session.messages.last(),
                Some(Message::Text { text, .. }) if text == &session.preview));
        }
    }
    view(&f, &id, Stage::Stopped);
    // Model the last confirmed image. An unconfirmed final write may
    // leave only the paused claim on disk.
    let mut restored = if case == Confirmed { image(&f) } else { claim }
        .into_inner()
        .unwrap();
    crate::prompt_queue::wait_delivery::recover(&mut restored);
    let mut boot = test_app_state();
    let _boot_writer = DeliveryWriter::attach(&mut boot);
    *boot.inner.lock().unwrap() = restored;
    boot.request_recovered_wait_rows();
    boot.dispatch_orphaned_workflow_prompts();
    let inner = boot.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&f.session).unwrap()];
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert_eq!(record.queued_prompts.is_empty(), case == Confirmed);
    assert_eq!(record.prompt_deliveries[&id].attempt, 0);
}
