//! A prompt already waiting when a turn ends opens on the item the tracker
//! focused during that turn, not on the association the ended turn opened with.
use super::*;

struct QueuedSuccessor {
    turn: EOCheckedTurn,
    transport: Arc<FocusSelectingTransport>,
    first: EngramControlWorkBinding,
    second: EngramControlWorkBinding,
    first_name: EngramSourceRootResponse,
    held: EngramHeldClaims,
}

/// The step a prompt names for returning to the second item. It is given
/// under a condition: the claim can end after the read the line rests on.
const RETURN_TO_THE_SECOND_ITEM: &str = "If this session still holds its claim on w-second, renewing that claim in the tracker moves the focus back";

/// Two held items with their own named roots. The session's association is
/// the second, as after the turn in which its root was named.
fn queued_successor(label: &str) -> QueuedSuccessor {
    let (turn, first_path) = confirmation_root(label);
    let transport = FocusSelectingTransport::new(turn.transport.clone());
    turn.state.install_control_test_transport(transport.clone());
    let mut held = naming_claim(label);
    let first = held.items[0].control_binding.clone().unwrap();
    let second = test_control_work_binding(&format!("{label}-second"), 1);
    held.items.push(second_claim(&second));
    let first_name = request_naming(&turn, label, Some(&first_path), vec![held.clone()]).unwrap();
    let second_path = turn.root.join(".worktrees").join("second");
    run_git_test_command(
        &turn.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "second",
            second_path.to_str().unwrap(),
        ],
    );
    turn.transport.register_named_root_run(&second);
    focus(&turn, &held, &second);
    turn.state
        .name_engram_source_root(
            &turn.session_id,
            EngramSourceRootRequest {
                work: "w-second".to_owned(),
                path: Some(Some(second_path.to_string_lossy().into_owned())),
            },
        )
        .unwrap();
    // The producer fixture accepts one association at a time: the second
    // item's, until the ended turn's report has settled.
    turn.transport.enable_named_roots(&turn.session_id, &second);
    QueuedSuccessor {
        turn,
        transport,
        first,
        second,
        first_name,
        held,
    }
}

fn queue_behind_the_active_turn(turn: &EOCheckedTurn, text: &str) {
    assert!(matches!(
        turn.state
            .dispatch_turn(
                &turn.session_id,
                SendMessageRequest {
                    text: text.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .unwrap(),
        DispatchTurnResult::Queued
    ));
}

fn successor_opening(turn: &EOCheckedTurn, previous_ref: &str) -> EngramRuntimeOpeningRoot {
    turn.record(|record| {
        let next = record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .expect("the queued prompt opened its own turn");
        assert_ne!(next.host_turn_ref, previous_ref);
        next.opening_root
            .clone()
            .expect("the successor opened with an association")
    })
}

#[test]
fn a_queued_successor_opens_on_the_held_item_focused_during_the_ended_turn() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-held");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    assert_eq!(
        f.turn
            .record(|record| record.engram.observed_opening().unwrap().binding.clone()),
        f.second
    );
    // A tracker write on the first held item moves the session focus to it.
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor for the first item.");
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor for the first item."));
    let opening = successor_opening(&f.turn, &previous_ref);
    assert_eq!(
        opening.binding, f.first,
        "the successor opened on the item its predecessor had already left"
    );
    let root = opening
        .source_root
        .expect("the focused item's named root owns the successor");
    assert_eq!(root.root, *f.first_name.root.as_ref().unwrap());
    assert_eq!(root.generation, f.first_name.generation);
    assert!(!prompt.contains("runtime_observation_scope_changed"));

    // The ended turn stays reported under the item it opened with.
    let guard = phase_sync::PollGuard::new();
    while !f.turn.record(|record| {
        record
            .engram
            .unadmitted_reports
            .iter()
            .any(|report| report.host_turn_ref == previous_ref && report.is_settled())
    }) {
        guard.wait("the ended turn's report settles under its own item");
    }
    assert_recorded_turn(&f.turn, &previous_ref);
    let requests = f.turn.transport.requests();
    let sighting = requests
        .iter()
        .find(|sent| {
            sent.request["idempotency_key"] == format!("termal-source-sighting:{previous_ref}")
        })
        .expect("the ended turn keeps its own sighting");
    assert_eq!(sighting.request["binding"], json!(f.second));

    f.turn
        .transport
        .enable_named_roots(&f.turn.session_id, &f.first);
    let next_ref = observed_turn_ref(&f.turn);
    f.turn.end();
    settle_close(&f.turn);
    assert_named_sighting(
        &f.turn,
        &next_ref,
        &f.first,
        f.first_name.root.as_ref().unwrap(),
        f.first_name.generation,
    );
}

// The closing read lists both claims, and the claim the ended turn opened
// with ends while the focused item's root proof is read for the publication.
// No later read shows that, so the line rests on the earlier answer: it
// offers the return only if the claim is still held, and says nothing of the
// claim's state.
#[test]
fn a_claim_that_ends_while_the_focus_is_published_is_offered_a_return_only_if_still_held() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let label = "focus-queued-successor-ending-told";
    let f = queued_successor(label);
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor while a claim ends.");
    let tracker = f.turn.transport.clone();
    let mut ended = focused_on(&f, &f.first);
    ended
        .items
        .retain(|claim| claim.claim_id != f.second.claim_id);
    // The first root read of this close is the proof for the ended turn's
    // report. The next one belongs to the publication of the first item.
    let proofs = f.transport.clone();
    let reads_before = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
    let seen = reads_before.clone();
    *f.transport.root_read_hook.lock().unwrap() = Some(Box::new(move || {
        let publication = proofs.clone();
        *publication.root_read_hook.lock().unwrap() = Some(Box::new(move || {
            seen.store(
                tracker.held_claim_reads(),
                std::sync::atomic::Ordering::SeqCst,
            );
            tracker.replace_held_claims([Ok(ended)]);
        }));
    }));
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor while a claim ends."));
    assert_eq!(successor_opening(&f.turn, &previous_ref).binding, f.first);
    assert!(
        prompt.contains(&format!(
            "The previous turn opened for w-second; the tracker now puts this session on w-{label}."
        )) && prompt.contains(RETURN_TO_THE_SECOND_ITEM)
            && !prompt.contains("no longer lists"),
        "{prompt}"
    );
    assert!(
        f.transport.root_read_hook.lock().unwrap().is_none(),
        "the publication read the first item's root"
    );
    assert_eq!(
        f.turn.transport.held_claim_reads(),
        reads_before.load(std::sync::atomic::Ordering::SeqCst),
        "the publication read the held claims after the focused item's root proof"
    );
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

// A write on another item the session holds takes its following turns to that
// item. The first prompt after it says so and names the write that returns
// the session to the item it left, and that write does return it.
#[test]
fn a_focus_that_moved_between_held_items_tells_the_next_prompt_how_to_return() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let label = "focus-queued-successor-told";
    let f = queued_successor(label);
    f.turn
        .begin("Work under the second item, then write to the first.");
    let first_ref = observed_turn_ref(&f.turn);
    let second_root = f
        .turn
        .record(|record| {
            record
                .engram
                .observed_opening()
                .unwrap()
                .source_root
                .clone()
        })
        .expect("the turn opened in the second item's named root");
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor for the first item.");
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(
        prompt.contains(&format!(
            "The previous turn opened for w-second; the tracker now puts this session on w-{label}."
        )) && prompt.contains(&format!("turns open for w-{label}, not for w-second"))
            && prompt.contains(RETURN_TO_THE_SECOND_ITEM),
        "{prompt}"
    );
    assert_eq!(successor_opening(&f.turn, &first_ref).binding, f.first);
    let guard = phase_sync::PollGuard::new();
    while !f.turn.record(|record| {
        record
            .engram
            .unadmitted_reports
            .iter()
            .any(|report| report.host_turn_ref == first_ref && report.is_settled())
    }) {
        guard.wait("the first turn's report settles under the second item");
    }

    // The write the line names: the second item's claim is renewed during
    // the turn that runs for the first item, and the focus is on it again.
    f.turn
        .transport
        .enable_named_roots(&f.turn.session_id, &f.first);
    let second_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.second);
    queue_behind_the_active_turn(&f.turn, "Queued successor back on the second item.");
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(
        prompt.contains("Queued successor back on the second item.")
            && prompt.contains(&format!(
                "The previous turn opened for w-{label}; the tracker now puts this session on w-second."
            )),
        "{prompt}"
    );
    let opening = successor_opening(&f.turn, &second_ref);
    assert_eq!(
        opening.binding, f.second,
        "the write the line named did not return the session to the item it left"
    );
    let root = opening
        .source_root
        .expect("the second item's named root owns the turn again");
    assert_eq!(root.root, second_root.root);
    assert_eq!(root.generation, second_root.generation);
}

// The session revised the item its turn opened with and then wrote to another
// item it holds. The revised item's claim is still held, but the ended turn
// can no longer be reported under it: its refusal names the write that
// returns the session to that item.
#[test]
fn a_turn_refused_after_its_item_was_revised_tells_the_next_prompt_how_to_return() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let label = "focus-queued-successor-revised";
    let f = queued_successor(label);
    f.turn
        .begin("Revise the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    let mut held = f.held.clone();
    for claim in &mut held.items {
        claim.focused = claim.claim_id == f.first.claim_id;
        if claim.claim_id == f.second.claim_id {
            claim.control_binding.as_mut().unwrap().work_revision += 1;
        }
    }
    f.turn.transport.replace_held_claims([Ok(held)]);
    queue_behind_the_active_turn(&f.turn, "Queued successor after a revision.");
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(
        prompt.contains(&format!("not captured because focus moved to w-{label}"))
            && prompt.contains("refreshed for a later opening")
            && prompt.contains(RETURN_TO_THE_SECOND_ITEM),
        "{prompt}"
    );
    assert_eq!(successor_opening(&f.turn, &previous_ref).binding, f.first);
    let diagnostic =
        runtime_predecessor_diagnostic(&f.turn.state, &f.turn.session_id, &previous_ref, || {
            panic!("a refused turn has no report to read")
        })
        .unwrap();
    let diagnostic = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(diagnostic["observation"], "terminal_no_report");
    assert_eq!(
        diagnostic["scopeMismatch"],
        json!({"category": "work_revision", "pinned": f.second.work_revision,
            "current": f.second.work_revision + 1})
    );
}

// A note or an add on an item the session holds no claim on moves the
// tracker's focus away from every claim it holds. The session's turns stay
// with the claim it is working under, in that claim's named root.
#[test]
fn a_tracker_write_on_an_item_the_session_does_not_hold_leaves_its_turns_on_the_held_item() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-unheld");
    f.turn
        .begin("Work under the second item, then write to an item held by nobody here.");
    let previous_ref = observed_turn_ref(&f.turn);
    let opened = f
        .turn
        .record(|record| record.engram.observed_opening().unwrap().clone());
    assert_eq!(opened.binding, f.second);
    let named = opened
        .source_root
        .clone()
        .expect("the turn opened in the second item's named root");
    // The write focuses an item outside the session's claims, so none of the
    // claims it holds is the focused one.
    let mut unfocused = f.held.clone();
    for claim in &mut unfocused.items {
        claim.focused = false;
    }
    f.turn.transport.replace_held_claims([Ok(unfocused)]);
    queue_behind_the_active_turn(&f.turn, "Queued successor after the write elsewhere.");
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor after the write elsewhere."));
    assert!(
        !prompt.contains("runtime_observation_scope_changed")
            && !prompt.contains("not captured because focus moved"),
        "{prompt}"
    );
    let opening = successor_opening(&f.turn, &previous_ref);
    assert_eq!(
        opening.binding, f.second,
        "a write on an item the session does not hold took its next turn off the held item"
    );
    let root = opening
        .source_root
        .expect("the held item's named root still owns the successor");
    assert_eq!(root.root, named.root);
    assert_eq!(root.generation, named.generation);

    // The turn in which the write happened is reported under the held item.
    let guard = phase_sync::PollGuard::new();
    while !f.turn.record(|record| {
        record
            .engram
            .unadmitted_reports
            .iter()
            .any(|report| report.host_turn_ref == previous_ref && report.is_settled())
    }) {
        guard.wait("the ended turn's report settles under the held item");
    }
    assert_recorded_turn(&f.turn, &previous_ref);
    assert_named_sighting(
        &f.turn,
        &previous_ref,
        &f.second,
        &named.root,
        named.generation,
    );

    // So is the turn after it.
    let next_ref = observed_turn_ref(&f.turn);
    f.turn.end();
    settle_close(&f.turn);
    assert_named_sighting(&f.turn, &next_ref, &f.second, &named.root, named.generation);
}

#[test]
fn a_failed_closing_read_does_not_keep_the_successor_waiting() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-unanswered");
    f.turn
        .begin("The tracker stops answering before this turn ends.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a failed read.");
    f.turn
        .transport
        .observation_policy_errors
        .lock()
        .unwrap()
        .push_back(EngramTransportError::protocol(
            "the producer is unavailable",
        ));
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind a failed read."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "a closing read that failed cannot have published another focus"
    );
    // Retire the ended turn's retry before teardown.
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_naming_in_flight_does_not_keep_the_successor_waiting_for_the_closing_read() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-naming");
    f.turn
        .begin("A naming still owns the binding when this turn ends.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor beside a naming in flight.");
    // The closing capture waits for this owner, so it reads no focus. The
    // observation worker is occupied elsewhere and cannot say so itself.
    f.turn.record_mut(|record| {
        record.engram.source_root_bind_owner = Some(Uuid::new_v4());
        record.engram.unadmitted_worker_running = true;
    });
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor beside a naming in flight."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "no closing read ran, so no other focus was published"
    );
    f.turn.record(|record| {
        assert!(
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(
                    |job| job.trace.host_turn_ref == previous_ref && job.terminal_failure.is_none()
                ),
            "the ended turn's capture still waits for the naming"
        )
    });
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_queued_successor_opens_on_the_focused_item_after_its_predecessors_claim_ended() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut f = queued_successor("focus-queued-successor-ended");
    f.turn
        .begin("Finish the second item, then continue with the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    // The second item's claim ends during the turn; the first is focused.
    f.held
        .items
        .retain(|claim| claim.claim_id != f.second.claim_id);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor after the claim ended.");
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor after the claim ended."));
    let opening = successor_opening(&f.turn, &previous_ref);
    assert_eq!(
        opening.binding, f.first,
        "the successor opened on an item whose claim had already ended"
    );
    // The ended turn's own scope did change: that refusal stays explicit and
    // reaches the turn that follows it.
    assert!(prompt.contains("runtime_observation_scope_changed"));
    assert!(prompt.contains("not captured because focus moved"));
    assert_private_focus_notice(&prompt, &[&f.first, &f.second]);
    f.turn.record(|record| {
        assert!(
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(|job| job.trace.host_turn_ref == previous_ref
                    && job.terminal_failure.is_some()
                    && job.scope.binding.as_ref() == Some(&f.second)),
            "the ended turn keeps its own refusal"
        )
    });

    f.turn
        .transport
        .enable_named_roots(&f.turn.session_id, &f.first);
    let next_ref = observed_turn_ref(&f.turn);
    f.turn.end();
    settle_close(&f.turn);
    assert_named_sighting(
        &f.turn,
        &next_ref,
        &f.first,
        f.first_name.root.as_ref().unwrap(),
        f.first_name.generation,
    );
}

fn closing_settled(f: &QueuedSuccessor) -> bool {
    f.turn.record(|record| {
        !record.engram.unadmitted_worker_running && record.engram.closing_focus_hold.is_none()
    })
}

/// The observation worker, stopped at the top of its loop each time a
/// closing pass has failed once more, until the test lets it go on. The stop
/// follows the job's count of failed attempts, which the worker reads before
/// it looks at any backoff: no clock decides whether the worker gets here,
/// and while it is stopped it has started no further pass.
struct ParkedWorker {
    state: AppState,
    parked: mpsc::Receiver<()>,
    resume: mpsc::Sender<()>,
}

fn hold_worker_after_each_failed_pass(turn: &EOCheckedTurn) -> ParkedWorker {
    let (parked_tx, parked) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel::<()>();
    let resume_rx = Mutex::new(resume_rx);
    let state = turn.state.clone();
    let session = turn.session_id.clone();
    let failed_passes = Mutex::new(0);
    *turn
        .state
        .runtime_observation_lifetime
        .install_hook
        .lock()
        .unwrap() = Some(Arc::new(move |phase| {
        if phase != "retry_inspected" {
            return;
        }
        let attempts = {
            let inner = state.inner.lock().unwrap();
            inner
                .find_session_index(&session)
                .into_iter()
                .flat_map(|index| &inner.sessions[index].engram.unadmitted_closing_jobs)
                .filter(|job| job.terminal_failure.is_none())
                .map(|job| job.attempts)
                .max()
                .unwrap_or(0)
        };
        let mut seen = failed_passes.lock().unwrap();
        if attempts > *seen {
            *seen = attempts;
            let _ = parked_tx.send(());
            // Returns at once after the test has dropped its end.
            let _ = resume_rx.lock().unwrap().recv_timeout(DEADLOCK_GUARD);
        }
    }));
    ParkedWorker {
        state: turn.state.clone(),
        parked,
        resume,
    }
}

impl ParkedWorker {
    /// Makes the failed closing job due and only then lets the worker leave
    /// the stop, so its next pass starts without any backoff.
    fn retry_now(&self, turn: &EOCheckedTurn) {
        self.retry(turn, false);
    }

    /// As `retry_now`, with the closing job on the last attempt it has.
    fn retry_for_the_last_time(&self, turn: &EOCheckedTurn) {
        self.retry(turn, true);
    }

    fn retry(&self, turn: &EOCheckedTurn, last: bool) {
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&turn.session_id).unwrap();
            inner.sessions[index]
                .engram
                .unadmitted_closing_jobs
                .mutate_each(|job| {
                    job.retry_at = unadmitted_observation_timestamp();
                    if last {
                        job.attempts = ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS - 1;
                    }
                    true
                });
            inner.stamp_session_at_index(index);
            turn.state
                .persist_session_internal_locked(&inner, &turn.session_id)
                .unwrap();
        }
        self.resume.send(()).unwrap();
    }
}

impl Drop for ParkedWorker {
    fn drop(&mut self) {
        // The stop holds the state it belongs to.
        *self
            .state
            .runtime_observation_lifetime
            .install_hook
            .lock()
            .unwrap() = None;
    }
}

fn still_waiting(f: &QueuedSuccessor, reason: &str) {
    f.turn.record(|record| {
        assert!(record.engram.unadmitted_active_turn.is_none(), "{reason}");
        assert!(engram_closing_focus_pending(record), "{reason}");
        assert_eq!(record.queued_prompts.len(), 1, "{reason}");
        assert_eq!(
            record.engram.work_binding.as_ref(),
            Some(&f.second),
            "{reason}"
        );
    })
}

/// The ended turn's report settles under the item that turn opened with, and
/// the turn that followed it on the first item closes under that item.
fn close_the_successor_on_the_first_item(f: &QueuedSuccessor, previous_ref: &str) {
    let guard = phase_sync::PollGuard::new();
    while !f.turn.record(|record| {
        record
            .engram
            .unadmitted_reports
            .iter()
            .any(|report| report.host_turn_ref == previous_ref && report.is_settled())
    }) {
        guard.wait("the ended turn's report settles under its own item");
    }
    assert_recorded_turn(&f.turn, previous_ref);
    f.turn
        .transport
        .enable_named_roots(&f.turn.session_id, &f.first);
    f.turn.end();
    settle_close(&f.turn);
}

#[test]
fn a_queued_successor_opens_before_the_report_of_a_turn_whose_focus_did_not_move() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-unmoved");
    f.turn.begin("Stay on the second item for this whole turn.");
    let previous_ref = observed_turn_ref(&f.turn);
    queue_behind_the_active_turn(&f.turn, "Queued successor on an unmoved focus.");
    let opened_before_the_report = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = opened_before_the_report.clone();
    let state = f.turn.state.clone();
    let session = f.turn.session_id.clone();
    let closed = previous_ref.clone();
    // The focus did not move, so nothing is published: the first root read
    // of this close is the proof for the ended turn's own report. That read
    // does not return before the waiting prompt has opened, which a prompt
    // that waited for the report could never do.
    *f.transport.root_read_hook.lock().unwrap() = Some(Box::new(move || {
        let guard = phase_sync::PollGuard::new();
        let opened = || {
            let inner = state.inner.lock().unwrap();
            inner.sessions[inner.find_session_index(&session).unwrap()]
                .engram
                .unadmitted_active_turn
                .as_ref()
                .is_some_and(|next| next.host_turn_ref != closed)
        };
        while !opened() {
            guard.wait("the waiting prompt opens before the ended turn's report");
        }
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
        let unreported = record
            .engram
            .unadmitted_closing_jobs
            .iter()
            .any(|job| job.trace.host_turn_ref == closed && job.terminal_failure.is_none())
            && !record
                .engram
                .unadmitted_reports
                .iter()
                .any(|report| report.host_turn_ref == closed);
        seen.store(unreported, std::sync::atomic::Ordering::SeqCst);
    }));
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor on an unmoved focus."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "the focus did not move"
    );
    let guard = phase_sync::PollGuard::new();
    while !f.turn.record(|record| {
        record
            .engram
            .unadmitted_reports
            .iter()
            .any(|report| report.host_turn_ref == previous_ref && report.is_settled())
    }) {
        guard.wait("the ended turn's report settles after its successor opened");
    }
    assert!(
        opened_before_the_report.load(std::sync::atomic::Ordering::SeqCst),
        "a successor behind an unmoved focus waited for the ended turn's report"
    );
    f.turn.end();
    settle_close(&f.turn);
}

#[test]
fn a_report_that_fails_after_the_focus_moved_is_retried_before_the_successor_opens() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-retried");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a retried report.");
    // The focus read succeeds. The proof for the ended turn's own report,
    // the first root read of this close, then fails once.
    f.transport
        .root_read_errors
        .lock()
        .unwrap()
        .push_back(EngramTransportError::protocol(
            "the producer dropped the root read",
        ));
    let worker = hold_worker_after_each_failed_pass(&f.turn);
    f.turn.end();
    receive(&worker.parked, "the worker stops after the failed report");
    still_waiting(
        &f,
        "the successor opened although the moved focus was not published yet",
    );

    // The retry falls due, and the tracker does not answer its focus read.
    // An earlier pass of this close has shown the focus moved, so the
    // successor keeps waiting for the next one.
    let mut unanswered = f.held.clone();
    for claim in &mut unanswered.items {
        claim.focused = claim.claim_id == f.first.claim_id;
    }
    f.turn.transport.replace_held_claims([
        Err(EngramTransportError::protocol(
            "the producer dropped the focus read",
        )),
        Ok(unanswered),
    ]);
    worker.retry_now(&f.turn);
    receive(
        &worker.parked,
        "the worker stops again after the unanswered focus read",
    );
    still_waiting(
        &f,
        "a retry that failed before its focus read released the successor",
    );

    // The next retry reads the focus again, prepares the report under the
    // second item and then publishes the focus.
    worker.retry_now(&f.turn);
    let prompt = delivered_naming_prompt(&f.turn);
    drop(worker);
    assert!(prompt.contains("Queued successor behind a retried report."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the successor opened on the item its predecessor had already left"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

#[test]
fn a_pass_that_fails_right_after_finding_the_focus_moved_keeps_the_successor_waiting() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-held-read");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a failed held-claim read.");
    // The observation worker is occupied elsewhere while this turn ends, so
    // the tracker's next answers belong to the closing pass alone: its focus
    // read finds the first item focused, and its read of the held claims,
    // which says whether the ended turn's claim is still held, fails.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    let mut moved = f.held.clone();
    for claim in &mut moved.items {
        claim.focused = claim.claim_id == f.first.claim_id;
    }
    f.turn.transport.replace_held_claims([
        Ok(moved.clone()),
        Err(EngramTransportError::protocol(
            "the producer dropped the held-claim read",
        )),
        Ok(moved),
    ]);
    let worker = hold_worker_after_each_failed_pass(&f.turn);
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    receive(&worker.parked, "the worker stops after the failed pass");
    still_waiting(
        &f,
        "a pass that found the focus moved and then failed released the successor",
    );

    worker.retry_now(&f.turn);
    let prompt = delivered_naming_prompt(&f.turn);
    drop(worker);
    assert!(prompt.contains("Queued successor behind a failed held-claim read."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the successor opened on the item its predecessor had already left"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

#[test]
fn a_closing_pass_overtaken_by_a_change_to_its_job_does_not_release_the_successor() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-overtaken");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind an overtaken pass.");
    // While the pass prepares the ended turn's report, that turn's closing
    // job changes and is saved: what the pass returns is no longer installed,
    // and the focus it read is published by no one.
    let state = f.turn.state.clone();
    let session = f.turn.session_id.clone();
    *f.transport.root_read_hook.lock().unwrap() = Some(Box::new(move || {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session).unwrap();
        inner.sessions[index]
            .engram
            .unadmitted_closing_jobs
            .mutate_each(|job| {
                job.last_error = Some("a change made while the pass was running".to_owned());
                true
            });
        inner.stamp_session_at_index(index);
        state
            .persist_session_internal_locked(&inner, &session)
            .unwrap();
    }));
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind an overtaken pass."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "a pass whose result was not installed released the successor"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

#[test]
fn a_closing_job_that_ends_by_a_failure_after_the_focus_moved_publishes_the_focus_read_then() {
    a_closing_job_ends_by_a_failure_after_the_focus_moved(
        "focus-queued-successor-ended-job",
        AfterEndedJob::FocusOnFirst,
    );
}

#[test]
fn a_closing_job_that_ends_by_a_failure_with_no_tracker_answer_says_nothing_was_installed() {
    a_closing_job_ends_by_a_failure_after_the_focus_moved(
        "focus-queued-successor-silent",
        AfterEndedJob::NoAnswer,
    );
}

// The claim the ended turn opened with ended while its closing job was
// retried. The focus is published all the same, and the next prompt is not
// told to renew a claim the session no longer holds.
#[test]
fn a_closing_job_that_ends_by_a_failure_after_its_claim_ended_names_no_return() {
    a_closing_job_ends_by_a_failure_after_the_focus_moved(
        "focus-queued-successor-ended-claim",
        AfterEndedJob::FocusOnFirstSecondEnded,
    );
}

// That claim is still listed when the ended job's publication first reads
// the focus, and is gone at its last read, which selects the same item. What
// the next prompt is told comes from that last read, and it is the last one
// the publication makes: the tracker answers no further read.
#[test]
fn a_claim_that_ends_during_the_publication_after_a_failure_names_no_return() {
    a_closing_job_ends_by_a_failure_after_the_focus_moved(
        "focus-queued-successor-ending-claim",
        AfterEndedJob::FocusOnFirstSecondEndsDuringThePublication,
    );
}

// The tracker cut its list of the session's claims short, and the claim the
// ended turn opened with is not among those listed: it may be one of those
// left out. The next prompt neither says that it ended nor how to return.
#[test]
fn a_closing_job_that_ends_by_a_failure_under_a_shortened_claim_list_states_no_claim_outcome() {
    a_closing_job_ends_by_a_failure_after_the_focus_moved(
        "focus-queued-successor-short-list",
        AfterEndedJob::FocusOnFirstSecondNotShown,
    );
}

/// What the tracker answers once the closing job has ended.
#[derive(Clone, Copy, PartialEq)]
enum AfterEndedJob {
    /// The first item is focused and both claims are held.
    FocusOnFirst,
    /// The first item is focused and the second item's claim is gone.
    FocusOnFirstSecondEnded,
    /// The first item is focused. The second item's claim is listed in the
    /// first answer and gone in the second, and there is no third answer.
    FocusOnFirstSecondEndsDuringThePublication,
    /// The first item is focused; the list leaves one claim out and does not
    /// show the second item's.
    FocusOnFirstSecondNotShown,
    NoAnswer,
}

fn a_closing_job_ends_by_a_failure_after_the_focus_moved(label: &str, after: AfterEndedJob) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor(label);
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind an ended closing job.");
    // The observation worker is occupied elsewhere while this turn ends, so
    // the tracker's next answers belong to the closing passes alone. The
    // first pass reads the first item as focused, and its read of the held
    // claims fails. The last pass does not get an answer to its focus read.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    let mut moved = f.held.clone();
    for claim in &mut moved.items {
        claim.focused = claim.claim_id == f.first.claim_id;
    }
    let unanswered = || {
        Err(EngramTransportError::protocol(
            "the producer dropped the read",
        ))
    };
    let without_the_second = |omitted| {
        let mut held = moved.clone();
        held.items
            .retain(|claim| claim.claim_id != f.second.claim_id);
        held.omitted = omitted;
        Ok(held)
    };
    let mut reads = vec![Ok(moved.clone()), unanswered(), unanswered()];
    match after {
        AfterEndedJob::FocusOnFirst => reads.push(Ok(moved.clone())),
        AfterEndedJob::FocusOnFirstSecondEnded => reads.push(without_the_second(0)),
        AfterEndedJob::FocusOnFirstSecondEndsDuringThePublication => {
            reads.extend([Ok(moved.clone()), without_the_second(0), unanswered()])
        }
        AfterEndedJob::FocusOnFirstSecondNotShown => reads.push(without_the_second(1)),
        AfterEndedJob::NoAnswer => reads.push(unanswered()),
    }
    f.turn.transport.replace_held_claims(reads);
    let worker = hold_worker_after_each_failed_pass(&f.turn);
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    receive(&worker.parked, "the worker stops after the failed pass");
    still_waiting(
        &f,
        "a pass that found the focus moved and then failed released the successor",
    );

    worker.retry_for_the_last_time(&f.turn);
    let prompt = delivered_naming_prompt(&f.turn);
    drop(worker);
    assert!(prompt.contains("Queued successor behind an ended closing job."));
    let opening = successor_opening(&f.turn, &previous_ref).binding;
    if after != AfterEndedJob::NoAnswer {
        assert_eq!(
            opening, f.first,
            "the focus a pass had found moved was dropped when the closing job ended"
        );
        assert!(!prompt.contains("future source root"));
        let moved_line = format!(
            "The previous turn opened for w-second; the tracker now puts this session on w-{label}."
        );
        match after {
            AfterEndedJob::FocusOnFirst => assert!(
                prompt.contains(&moved_line) && prompt.contains(RETURN_TO_THE_SECOND_ITEM),
                "the successor opened on the focused item without being told: {prompt}"
            ),
            AfterEndedJob::FocusOnFirstSecondNotShown => assert!(
                prompt.contains(&moved_line)
                    && prompt
                        .contains("does not show whether it still holds its claim on w-second")
                    && !prompt.contains("no longer lists")
                    && !prompt.contains("renewing that claim"),
                "a shortened list was read as the claim's end or as its presence: {prompt}"
            ),
            _ => assert!(
                prompt.contains("The tracker no longer lists this session's claim on w-second.")
                    && prompt.contains(&format!("turns open for w-{label}"))
                    && !prompt.contains("renewing that claim"),
                "the successor was told to renew a claim the session no longer holds: {prompt}"
            ),
        }
    } else {
        assert_eq!(opening, f.second, "nothing could be read, so nothing moved");
        assert!(
            prompt.contains("no future source root was installed"),
            "the successor opened on the old item without being told: {prompt}"
        );
    }
    f.turn.record(|record| {
        assert!(
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(
                    |job| job.trace.host_turn_ref == previous_ref && job.terminal_failure.is_some()
                ),
            "the ended turn's closing job ended by its failure"
        )
    });
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

/// The tracker now shows a newer root event for the ended turn's claim: that
/// turn's report is refused for good, while its claim is still held.
fn refuse_the_ended_turns_report(f: &QueuedSuccessor) {
    let mut roots = f.turn.transport.named_roots.lock().unwrap();
    let roots = roots.as_mut().unwrap();
    let mut proof = roots
        .request(
            &f.turn.session_id,
            &EngramControlRequest::NamedRootRead {
                run_id: f.second.run_id.clone(),
                claim_id: f.second.claim_id.clone(),
            },
        )
        .unwrap()
        .unwrap();
    let generation = proof["named_root"]["generation"].as_i64().unwrap() + 1;
    let position = proof["read_cut"]["position"].as_i64().unwrap() + 1;
    proof["named_root"]["generation"] = json!(generation);
    proof["latest_event"]["generation"] = json!(generation);
    proof["latest_event"]["event"] = json!(sha256_hex(b"a newer root event"));
    proof["latest_event"]["position"]["position"] = json!(position);
    proof["read_cut"]["position"] = json!(position);
    roots.root_reads.insert(f.second.claim_id.clone(), proof);
}

#[test]
fn a_focus_that_returned_while_a_report_was_refused_is_not_published() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-returned");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a returned focus.");
    refuse_the_ended_turns_report(&f);
    // While the proof for the ended turn's report is read, after the closing
    // pass has read the first item as focused, the session writes to the
    // second item again.
    let tracker = f.turn.transport.clone();
    let mut returned = f.held.clone();
    for claim in &mut returned.items {
        claim.focused = claim.claim_id == f.second.claim_id;
    }
    *f.transport.root_read_hook.lock().unwrap() = Some(Box::new(move || {
        tracker.replace_held_claims([Ok(returned)]);
    }));
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind a returned focus."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "a focus read before the report was refused was published after the focus had returned"
    );
    assert!(
        !prompt.contains("future source root"),
        "nothing was refused: the association the session had is the focused one"
    );
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_focus_that_returns_during_the_publication_after_a_refused_report_is_not_published() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-returning");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a returning focus.");
    refuse_the_ended_turns_report(&f);
    // The first root read of this close is the proof for the ended turn's
    // report. The next one belongs to the publication of the first item,
    // after the focus was read again as still on it. While that proof is
    // read, the session writes to the second item again.
    let tracker = f.turn.transport.clone();
    let proofs = f.transport.clone();
    let mut returned = f.held.clone();
    for claim in &mut returned.items {
        claim.focused = claim.claim_id == f.second.claim_id;
    }
    *f.transport.root_read_hook.lock().unwrap() = Some(Box::new(move || {
        let publication = proofs.clone();
        *publication.root_read_hook.lock().unwrap() = Some(Box::new(move || {
            tracker.replace_held_claims([Ok(returned)]);
        }));
    }));
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind a returning focus."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "a focus that returned while its root was read was published all the same"
    );
    assert!(
        !prompt.contains("future source root"),
        "nothing was refused: the association the session had is the focused one"
    );
    assert!(
        f.transport.root_read_hook.lock().unwrap().is_none(),
        "the publication read the first item's root"
    );
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_report_refused_for_good_after_the_focus_moved_still_publishes_the_focus() {
    a_refused_report_still_publishes_the_focus("focus-queued-successor-unreported", false);
}

#[test]
fn a_refused_report_that_spent_its_budget_still_publishes_the_focus() {
    a_refused_report_still_publishes_the_focus("focus-queued-successor-spent", true);
}

fn a_refused_report_still_publishes_the_focus(label: &str, spend_the_budget: bool) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor(label);
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind an unreported turn.");
    refuse_the_ended_turns_report(&f);
    if spend_the_budget {
        // The proof for the ended turn's own report, the first root read of
        // this close, uses up everything the closing pass had left.
        let clock = f.turn.state.engram_budget_clock();
        *f.transport.root_read_hook.lock().unwrap() = Some(Box::new(move || {
            clock.advance(Duration::from_secs(3600));
        }));
    }
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind an unreported turn."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the focus the failed pass had read was dropped with its report"
    );
    f.turn.record(|record| {
        assert!(
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(|job| job.trace.host_turn_ref == previous_ref
                    && job.terminal_failure.is_some()
                    && job.scope.binding.as_ref() == Some(&f.second)),
            "the ended turn keeps its own refusal under the item it opened with"
        );
        assert!(
            !record
                .engram
                .unadmitted_reports
                .iter()
                .any(|report| report.host_turn_ref == previous_ref),
            "a refused report must not be sent"
        );
    });
    f.turn
        .transport
        .enable_named_roots(&f.turn.session_id, &f.first);
    f.turn.end();
    settle_close(&f.turn);
}

#[test]
fn an_explicit_resume_or_send_on_a_paused_queue_is_refused_while_the_closing_read_decides() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-paused");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Paused successor.");
    f.turn
        .record_mut(|record| record.set_auto_dispatch_blocked(true));
    let state = f.turn.state.clone();
    let session = f.turn.session_id.clone();
    let (refused_tx, refused_rx) = mpsc::channel();
    // The first root read of this close follows the focus read and precedes
    // any publication: the closing read is still deciding.
    *f.transport.root_read_hook.lock().unwrap() = Some(Box::new(move || {
        let resume = state
            .resume_local_session_queue(&session, None)
            .err()
            .map(|error| error.message);
        let send = state
            .dispatch_human_turn(
                &session,
                SendMessageRequest {
                    text: "An explicit send while the previous turn is closing.".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .err()
            .map(|error| error.message);
        refused_tx.send((resume, send)).unwrap();
    }));
    f.turn.end();

    let (resume, send) = receive(&refused_rx, "both explicit actions meet the closing read");
    assert_eq!(
        resume.as_deref(),
        Some(ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL),
        "a Resume during the closing read succeeded having started nothing"
    );
    assert_eq!(
        send.as_deref(),
        Some(ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL),
        "a Send during the closing read was accepted behind the pause"
    );
    let guard = phase_sync::PollGuard::new();
    while !closing_settled(&f) {
        guard.wait("the closing read decides and its worker retires");
    }
    f.turn.record(|record| {
        assert!(
            record.engram.unadmitted_active_turn.is_none(),
            "the release of the closing read passed the pause"
        );
        assert!(record.orchestrator_auto_dispatch_blocked);
        assert_eq!(
            record.queued_prompts.len(),
            1,
            "the refused Send left a prompt behind the pause"
        );
        assert_eq!(
            record.engram.work_binding.as_ref(),
            Some(&f.first),
            "the paused queue's next opening still gets the focused item"
        );
        assert!(
            record
                .engram
                .unadmitted_reports
                .iter()
                .any(|report| report.host_turn_ref == previous_ref),
            "the ended turn keeps its report under the item it opened with"
        );
    });
}

#[test]
fn a_closing_row_the_store_refuses_does_not_keep_the_successor_waiting() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-refused-row");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a refused row.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    // The session's row changes once more, and the store refuses that write:
    // the closing job the worker holds never matches a saved row.
    f.turn.record_mut(|record| {
        record.engram.unadmitted_closing_jobs.mutate_each(|job| {
            job.last_error = Some("a change the store never saved".to_owned());
            true
        });
    });
    f.turn.record(|record| {
        assert!(engram_closing_focus_pending(record));
        assert_eq!(record.queued_prompts.len(), 1);
    });
    let refused = collect_persist_delta_from_shared_state(&f.turn.state.inner, 0);
    assert!(
        refused
            .changed_sessions
            .iter()
            .any(|row| row.session.id == f.turn.session_id)
    );
    retain_unpersisted_session_changes(&f.turn.state.inner, &refused, &[]);

    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind a refused row."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "no closing read ran from the refused row, so no other focus was published"
    );
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_refused_rewrite_of_a_saved_closing_row_keeps_the_successor_waiting() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-saved-row");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a saved row.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    // The store has the ended turn's closing job.
    {
        let inner = f.turn.state.inner.lock().unwrap();
        f.turn
            .state
            .persist_session_internal_locked(&inner, &f.turn.session_id)
            .unwrap();
    }
    // A later write of the same row is refused. The closing job in it is the
    // one the store already has, so the closing read can still run from it.
    let refused = collect_persist_delta_from_shared_state(&f.turn.state.inner, 0);
    assert!(
        refused
            .changed_sessions
            .iter()
            .any(|row| row.session.id == f.turn.session_id)
    );
    retain_unpersisted_session_changes(&f.turn.state.inner, &refused, &[]);
    still_waiting(
        &f,
        "the refusal of a row ended the wait for a job the store has",
    );
    f.turn
        .state
        .release_closing_focus_hold_refused_by_store(&f.turn.session_id);
    still_waiting(
        &f,
        "a saved closing job was taken for one the store refused",
    );

    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind a saved row."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the closing read ran from the saved job and published the focus it found"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

#[test]
fn an_older_entry_the_store_never_saved_does_not_keep_the_worker_from_the_saved_closing_job() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-older-entry");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind an older entry.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    // The store has the ended turn's closing job.
    {
        let inner = f.turn.state.inner.lock().unwrap();
        f.turn
            .state
            .persist_session_internal_locked(&inner, &f.turn.session_id)
            .unwrap();
    }
    // The same row carries the closing job of an older turn under another
    // association, due before the ended turn's, as it stands after a change
    // the store has not saved. The next write of the row is refused.
    f.turn.record_mut(|record| {
        let mut older = record
            .engram
            .unadmitted_closing_jobs
            .iter()
            .find(|job| job.trace.host_turn_ref == previous_ref)
            .unwrap()
            .clone();
        older.trace.host_turn_ref = "an-older-turn".to_owned();
        older.scope.binding = Some(test_control_work_binding("an-older-item", 1));
        older.retry_at = "2000-01-01T00:00:00.000Z".to_owned();
        record.engram.unadmitted_closing_jobs.insert_at(0, older);
    });
    let refused = collect_persist_delta_from_shared_state(&f.turn.state.inner, 0);
    assert!(
        refused
            .changed_sessions
            .iter()
            .any(|row| row.session.id == f.turn.session_id)
    );
    retain_unpersisted_session_changes(&f.turn.state.inner, &refused, &[]);
    still_waiting(
        &f,
        "the refusal of a row ended the wait for a job the store has",
    );

    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind an older entry."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the closing read ran from the saved job although an older entry was never saved"
    );
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn an_unsettled_authority_of_the_other_item_still_holds_the_successor() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-unsettled");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor beside an unsettled authority.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    // The first item's root is acknowledged, and its authority is between
    // two published states while the turn ends.
    let authority = |change: &mut dyn FnMut(&mut Option<EngramAuthorityTransition>)| {
        let mut inner = f.turn.state.inner.lock().unwrap();
        let history = inner
            .engram_work_naming_history
            .iter_mut()
            .find(|history| history.work_id == f.first.work_id)
            .expect("the first item has an acknowledged naming history");
        change(&mut history.transition);
    };
    let mut published = None;
    authority(&mut |transition| published = transition.take());
    assert!(published.is_some());
    f.turn.end();
    still_waiting(
        &f,
        "an acknowledged root whose authority was unsettled at the close armed no wait",
    );

    // It settles before the closing read.
    authority(&mut |transition| *transition = published.take());
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor beside an unsettled authority."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the successor opened on the item its predecessor had already left"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

/// The held claims as the tracker answers them with `selected` focused.
fn focused_on(f: &QueuedSuccessor, selected: &EngramControlWorkBinding) -> EngramHeldClaims {
    let mut held = f.held.clone();
    for claim in &mut held.items {
        claim.focused = claim.claim_id == selected.claim_id;
    }
    held
}

#[test]
fn a_failed_closing_pass_overtaken_by_a_change_to_its_job_does_not_release_the_successor() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-overtaken-failure");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind an overtaken failure.");
    // The observation worker is occupied elsewhere while this turn ends, so
    // the tracker's next answers belong to the closing passes alone: the
    // first focus read gets no answer, and the next one finds the first item
    // focused.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    f.turn.transport.replace_held_claims([
        Err(EngramTransportError::protocol(
            "the producer dropped the focus read",
        )),
        Ok(focused_on(&f, &f.first)),
    ]);
    // While that first read is under way, the ended turn's closing job
    // changes and is saved: the failure the pass returns is charged to no
    // job, and no pass has read the focus yet.
    let state = f.turn.state.clone();
    let session = f.turn.session_id.clone();
    *f.transport.focus_read_hook.lock().unwrap() = Some(Box::new(move || {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session).unwrap();
        inner.sessions[index]
            .engram
            .unadmitted_closing_jobs
            .mutate_each(|job| {
                job.last_error = Some("a change made while the pass was running".to_owned());
                true
            });
        inner.stamp_session_at_index(index);
        state
            .persist_session_internal_locked(&inner, &session)
            .unwrap();
    }));
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind an overtaken failure."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "a failure that was installed on no job released the successor before any focus read"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

/// How the older turn's closing job ends while a later turn's is awaited.
#[derive(Clone, Copy, PartialEq)]
enum OlderJob {
    /// Its report fails for good on the last attempt it has.
    FailsForGood,
    /// Its report is recorded.
    ReportsLate,
    /// The claim both turns opened with has ended: neither is captured.
    LostItsClaim,
}

#[test]
fn an_older_closing_job_that_ends_by_a_failure_publishes_nothing_under_a_later_turns_wait() {
    an_older_closing_job_publishes_nothing_under_a_later_turns_wait(
        "focus-queued-successor-older-job",
        OlderJob::FailsForGood,
    );
}

#[test]
fn an_older_closing_job_that_reports_late_publishes_nothing_under_a_later_turns_wait() {
    an_older_closing_job_publishes_nothing_under_a_later_turns_wait(
        "focus-queued-successor-older-report",
        OlderJob::ReportsLate,
    );
}

#[test]
fn an_older_closing_job_whose_claim_ended_tells_the_next_prompt_nothing_under_a_later_turns_wait() {
    an_older_closing_job_publishes_nothing_under_a_later_turns_wait(
        "focus-queued-successor-older-claim",
        OlderJob::LostItsClaim,
    );
}

fn an_older_closing_job_publishes_nothing_under_a_later_turns_wait(label: &str, older: OlderJob) {
    let fails = older == OlderJob::FailsForGood;
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor(label);
    f.turn
        .begin("Stay on the second item while the tracker is silent.");
    let older_ref = observed_turn_ref(&f.turn);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a silent tracker.");
    // The observation worker is occupied elsewhere while this turn ends, so
    // the tracker's next answer belongs to the closing pass alone: its focus
    // read gets none. No pass has found the focus moved, so the queued
    // prompt opens its turn, still on the second item.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    f.turn.transport.replace_held_claims([
        Err(EngramTransportError::protocol(
            "the producer dropped the focus read",
        )),
        Ok(focused_on(&f, &f.second)),
    ]);
    let worker = hold_worker_after_each_failed_pass(&f.turn);
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    receive(
        &worker.parked,
        "the worker stops after the unanswered focus read",
    );
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor behind a silent tracker."));
    assert_eq!(
        successor_opening(&f.turn, &older_ref).binding,
        f.second,
        "no closing read had found another focus"
    );
    let later_ref = observed_turn_ref(&f.turn);

    // During the later turn the session writes to the first item. That turn
    // ends with a prompt waiting behind it, and its own closing job is saved.
    let mut held = f.held.clone();
    if older == OlderJob::LostItsClaim {
        // The second item's claim ends during the later turn as well.
        held.items
            .retain(|claim| claim.claim_id != f.second.claim_id);
    }
    focus(&f.turn, &held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor of the later turn.");
    if fails {
        // The proof for the older turn's report, the next root read, fails.
        f.transport
            .root_read_errors
            .lock()
            .unwrap()
            .push_back(EngramTransportError::protocol(
                "the producer dropped the root read",
            ));
    }
    f.turn.end();
    // The older turn's closing job is due first and finds the focus on the
    // first item. Either it is on the last attempt it has and its report
    // fails for good, or its report is recorded now, or its claim has ended
    // and it is refused for good.
    {
        let mut inner = f.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&f.turn.session_id).unwrap();
        let updated = inner.sessions[index]
            .engram
            .unadmitted_closing_jobs
            .update_by_turn_ref(&older_ref, |older| {
                older.retry_at = "2000-01-01T00:00:00.000Z".to_owned();
                if fails {
                    older.attempts = ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS - 1;
                }
                true
            });
        assert!(updated, "the older turn's closing job still has a retry");
        inner.stamp_session_at_index(index);
        f.turn
            .state
            .persist_session_internal_locked(&inner, &f.turn.session_id)
            .unwrap();
    }
    worker.resume.send(()).unwrap();

    let prompt = delivered_naming_prompt(&f.turn);
    drop(worker);
    assert!(prompt.contains("Queued successor of the later turn."));
    assert_eq!(
        successor_opening(&f.turn, &later_ref).binding,
        f.first,
        "the later turn's own closing read publishes the focus"
    );
    f.turn.record(|record| {
        let reported = |turn: &str| {
            record
                .engram
                .unadmitted_reports
                .iter()
                .any(|report| report.host_turn_ref == turn)
        };
        let ended_by_failure = |turn: &str| {
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(|job| job.trace.host_turn_ref == turn && job.terminal_failure.is_some())
        };
        match older {
            OlderJob::FailsForGood => assert!(
                ended_by_failure(&older_ref),
                "the older turn's closing job ended by its failure"
            ),
            OlderJob::ReportsLate => {
                assert!(reported(&older_ref), "the older turn's report is recorded")
            }
            OlderJob::LostItsClaim => {
                assert!(ended_by_failure(&older_ref) && ended_by_failure(&later_ref));
                assert!(
                    prompt.contains("was refreshed for a later opening"),
                    "the later turn's closing read says what it published: {prompt}"
                );
                assert!(
                    !prompt.contains("Name that work's root"),
                    "the older job told the next prompt to name a root that is installed: {prompt}"
                );
                return;
            }
        }
        assert!(
            reported(&later_ref),
            "the older job published the focus under the later turn's wait, and the later turn lost its report"
        );
    });
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_focus_that_returns_while_the_focused_items_authority_is_published_is_not_published() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-authority-wait");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind an authority image.");
    refuse_the_ended_turns_report(&f);
    // The first item's root is acknowledged and its authority is unsettled,
    // so the publication of the first item saves that item's authority image
    // first. While the store acknowledges that image, after every focus read
    // that precedes it, the session writes to the second item again.
    let tracker = f.turn.transport.clone();
    let returned = focused_on(&f, &f.second);
    let waited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = waited.clone();
    {
        let mut inner = f.turn.state.inner.lock().unwrap();
        inner
            .engram_work_naming_history
            .iter_mut()
            .find(|history| history.work_id == f.first.work_id)
            .expect("the first item has an acknowledged naming history")
            .transition = None;
        inner.test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
            if boundary == "before_publication"
                && !seen.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                tracker.replace_held_claims([Ok(returned.clone())]);
            }
        }));
    }
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    f.turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
    assert!(prompt.contains("Queued successor behind an authority image."));
    assert!(
        waited.load(std::sync::atomic::Ordering::SeqCst),
        "the publication saved the first item's authority image"
    );
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "a focus that returned while the authority image was saved was published all the same"
    );
    assert!(
        !prompt.contains("future source root"),
        "nothing was refused: the association the session had is the focused one"
    );
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_prompt_opened_after_an_unchanged_focus_does_not_hold_up_the_ended_turns_report() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-slow-opening");
    f.turn.begin("Stay on the second item for this whole turn.");
    let previous_ref = observed_turn_ref(&f.turn);
    queue_behind_the_active_turn(&f.turn, "Queued successor behind a slow opening.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    // The opening of the waiting prompt stops before it starts anything, as
    // one that waits for the store does, until the test lets it go on.
    let (stopped_tx, stopped) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel::<()>();
    let resume_rx = Mutex::new(resume_rx);
    *f.turn
        .state
        .runtime_observation_lifetime
        .install_hook
        .lock()
        .unwrap() = Some(Arc::new(move |phase| {
        if phase == "closing_focus_drain" {
            let _ = stopped_tx.send(());
            let _ = resume_rx.lock().unwrap().recv_timeout(DEADLOCK_GUARD);
        }
    }));
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);

    // The closing pass reads the focus unchanged and goes on to the ended
    // turn's report, which is recorded while that opening is still stopped.
    let guard = phase_sync::PollGuard::new();
    while !f.turn.record(|record| {
        record
            .engram
            .unadmitted_reports
            .iter()
            .any(|report| report.host_turn_ref == previous_ref)
    }) {
        guard.wait("the ended turn's report is recorded while the opening is stopped");
    }
    f.turn.record(|record| {
        assert!(
            record.engram.unadmitted_active_turn.is_none(),
            "the waiting prompt was opened inside the closing pass, on that pass's budget"
        );
        assert_eq!(record.queued_prompts.len(), 1);
        assert!(
            record
                .engram
                .unadmitted_closing_jobs
                .iter()
                .all(|job| job.trace.host_turn_ref != previous_ref),
            "the ended turn's closing job left with its report"
        );
    });
    receive(&stopped, "the opening runs on a thread of its own");
    resume.send(()).unwrap();

    let prompt = delivered_naming_prompt(&f.turn);
    *f.turn
        .state
        .runtime_observation_lifetime
        .install_hook
        .lock()
        .unwrap() = None;
    assert!(prompt.contains("Queued successor behind a slow opening."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "the focus did not move"
    );
    f.turn.end();
    settle_close(&f.turn);
}

/// The name the first item's root carries now: its generation.
fn first_items_name(f: &QueuedSuccessor) -> u64 {
    let inner = f.turn.state.inner.lock().unwrap();
    inner
        .engram_work_source_roots
        .iter()
        .find(|root| root.work_id == f.first.work_id)
        .expect("the first item has a named root")
        .generation
}

/// A naming call for the first item that is in flight: the registration the
/// host keeps for the length of the call.
fn naming_of_the_first_item_in_flight(f: &QueuedSuccessor) -> EngramNamingWorkInFlightGuard {
    let store = {
        let inner = f.turn.state.inner.lock().unwrap();
        inner
            .engram_work_source_roots
            .iter()
            .find(|root| root.work_id == f.first.work_id)
            .expect("the first item has a named root")
            .store
            .clone()
    };
    EngramNamingWorkInFlightGuard::enter(
        &f.turn.state,
        &store,
        &f.first.work_id,
        &f.turn.session_id,
    )
}

#[test]
fn a_root_acknowledged_earlier_holds_the_successor_while_a_later_naming_of_it_is_in_flight() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-repeat-naming");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor beside a repeated naming.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    // A later naming call for the first item is in flight. It has installed
    // no new name: the item's root is the one acknowledged before.
    let naming = naming_of_the_first_item_in_flight(&f);
    f.turn.end();
    still_waiting(
        &f,
        "a later naming call for an acknowledged root hid that root from the wait",
    );
    drop(naming);

    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor beside a repeated naming."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the successor opened on the item its predecessor had already left"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

#[test]
fn a_new_name_is_acknowledged_once_the_naming_call_that_installed_it_has_returned() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-overlapping-naming");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor beside overlapping namings.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    // Two naming calls for the first item overlap. The one that installed
    // the item's name has returned; the other, which keeps that name, is
    // still in flight.
    let keeping = naming_of_the_first_item_in_flight(&f);
    let installing = naming_of_the_first_item_in_flight(&f);
    let name = first_items_name(&f);
    installing.mark_staged_name_locked(&mut f.turn.state.inner.lock().unwrap(), name);
    drop(installing);
    f.turn.end();
    still_waiting(
        &f,
        "the mark of a naming call that had returned still hid the root it acknowledged",
    );
    drop(keeping);

    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor beside overlapping namings."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the successor opened on the item its predecessor had already left"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

#[test]
fn an_older_naming_call_still_in_flight_does_not_hide_a_newer_name_of_the_same_claim() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-renamed");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor beside a replaced name.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    // Two naming calls for the first item's claim overlap. The older one
    // installed a name that has been replaced since, and is still in flight.
    // The newer one installed the name the root carries now, saw it
    // acknowledged and has returned.
    let name = first_items_name(&f);
    let replaced = name
        .checked_sub(1)
        .expect("an earlier name has an earlier generation");
    let older = naming_of_the_first_item_in_flight(&f);
    older.mark_staged_name_locked(&mut f.turn.state.inner.lock().unwrap(), replaced);
    let newer = naming_of_the_first_item_in_flight(&f);
    newer.mark_staged_name_locked(&mut f.turn.state.inner.lock().unwrap(), name);
    drop(newer);
    f.turn.end();
    still_waiting(
        &f,
        "an older naming call still in flight hid a newer acknowledged name of the same claim",
    );
    drop(older);

    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor beside a replaced name."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.first,
        "the successor opened on the item its predecessor had already left"
    );
    close_the_successor_on_the_first_item(&f, &previous_ref);
}

#[test]
fn a_new_name_whose_naming_is_still_in_flight_does_not_hold_the_successor() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-new-name");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor beside a new name.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    // The first item's name was installed by a naming call that has not
    // returned yet: its publication is not complete.
    let naming = naming_of_the_first_item_in_flight(&f);
    let name = first_items_name(&f);
    naming.mark_staged_name_locked(&mut f.turn.state.inner.lock().unwrap(), name);
    f.turn.end();

    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor beside a new name."));
    assert_eq!(
        successor_opening(&f.turn, &previous_ref).binding,
        f.second,
        "no closing read ran, so no other focus was published"
    );
    drop(naming);
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

// The same through the host's own naming call. A rename of the first item's
// root has installed the new name and has not returned: the successor of the
// turn that ends meanwhile is not held. Once the call has returned the name
// is acknowledged, and the successor of the next turn waits for the closing
// read.
#[test]
fn a_rename_holds_no_successor_before_it_returns_and_holds_the_next_one_after() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let label = "focus-queued-successor-real-rename";
    let f = queued_successor(label);
    let renamed = f.turn.root.join(".worktrees").join("renamed");
    run_git_test_command(
        &f.turn.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "renamed",
            renamed.to_str().unwrap(),
        ],
    );
    f.turn
        .begin("Work under the second item, then rename the first item's root.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor beside a rename in flight.");
    // The observation worker is occupied elsewhere while these turns end.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);

    let earlier_name = first_items_name(&f);
    let (parked_tx, parked_rx) = mpsc::channel();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let parked_at = gate.clone();
    f.turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |boundary| {
        if boundary == "after_naming_publication" {
            parked_tx.send(()).unwrap();
            phase_sync::wait_for_gate(&parked_at, true);
        }
    }));
    let second_ref = std::thread::scope(|scope| {
        let renaming = scope.spawn(|| {
            f.turn.state.name_engram_source_root(
                &f.turn.session_id,
                EngramSourceRootRequest {
                    work: format!("w-{label}"),
                    path: Some(Some(renamed.to_string_lossy().into_owned())),
                },
            )
        });
        receive(
            &parked_rx,
            "the rename installed its name and has yet to return",
        );
        assert_ne!(
            first_items_name(&f),
            earlier_name,
            "the rename installed a new name"
        );
        f.turn.end();
        let prompt = delivered_naming_prompt(&f.turn);
        assert!(prompt.contains("Queued successor beside a rename in flight."));
        assert_eq!(
            successor_opening(&f.turn, &previous_ref).binding,
            f.second,
            "no closing read ran, so no other focus was published"
        );
        let second_ref = observed_turn_ref(&f.turn);
        phase_sync::set_gate(&gate, true);
        renaming
            .join()
            .unwrap()
            .expect("the rename of the first item's root succeeds");
        second_ref
    });
    f.turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;

    // The call has returned: the new name is acknowledged like any other.
    queue_behind_the_active_turn(&f.turn, "Queued successor after the rename returned.");
    f.turn.end();
    still_waiting(
        &f,
        "a name whose naming call had returned did not hold the next successor",
    );

    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    let prompt = delivered_naming_prompt(&f.turn);
    assert!(prompt.contains("Queued successor after the rename returned."));
    assert_eq!(
        successor_opening(&f.turn, &second_ref).binding,
        f.first,
        "the successor opened on the item its predecessor had already left"
    );
    f.turn.state.runtime_observation_lifetime.stop_and_join();
}

#[test]
fn a_retiring_host_ends_the_wait_without_starting_the_successor() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let f = queued_successor("focus-queued-successor-retiring");
    f.turn
        .begin("Work under the second item, then write to the first.");
    let previous_ref = observed_turn_ref(&f.turn);
    focus(&f.turn, &f.held, &f.first);
    queue_behind_the_active_turn(&f.turn, "Queued successor on a retiring host.");
    // The observation worker is occupied elsewhere while this turn ends.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    f.turn.end();
    f.turn.record(|record| {
        assert!(engram_closing_focus_pending(record));
        assert_eq!(record.queued_prompts.len(), 1);
    });
    let nothing_started = |reason: &str| {
        f.turn.record(|record| {
            assert!(record.engram.closing_focus_hold.is_none(), "{reason}");
            assert!(!record.engram.unadmitted_worker_running, "{reason}");
            assert!(record.engram.unadmitted_active_turn.is_none(), "{reason}");
            assert_eq!(record.queued_prompts.len(), 1, "{reason}");
            assert_eq!(
                record.engram.work_binding.as_ref(),
                Some(&f.second),
                "{reason}"
            );
        })
    };

    // The host retires its observation workers before any closing read ran.
    f.turn.state.runtime_observation_lifetime.request_stop();
    // A kick that arrives afterwards reads no focus.
    f.turn
        .record_mut(|record| record.engram.unadmitted_worker_running = false);
    f.turn
        .state
        .start_runtime_observation_worker(&f.turn.session_id);
    nothing_started("a kick on a retired host started the waiting prompt");

    // A worker that was already running retires the same way.
    f.turn.record_mut(|record| {
        record.engram.closing_focus_hold = Some(EngramClosingFocusHold::of(&previous_ref));
        record.engram.unadmitted_worker_running = true;
    });
    f.turn
        .state
        .run_runtime_observation_worker(&f.turn.session_id);
    nothing_started("a retiring worker started the waiting prompt");
}
