// Post-completion and post-handoff named-root release/clear consistency:
// once Engram ends a session's hold (completion or accepted handoff),
// status, clear, and own-release agree without contradicting refusals,
// while live claims (including pending handoff offers and successor holds)
// stay protected.
use super::*;

struct SessionAwareHeldClaimsTransport {
    inner: Arc<ScriptedEngramControlTransport>,
    held_by_session: Mutex<BTreeMap<String, EngramHeldClaims>>,
    project_id: String,
}

impl SessionAwareHeldClaimsTransport {
    fn install(turn: &EOCheckedTurn, project_id: &str) -> Arc<Self> {
        let transport = Arc::new(Self {
            inner: turn.transport.clone(),
            held_by_session: Mutex::new(BTreeMap::new()),
            project_id: project_id.to_owned(),
        });
        turn.state.install_control_test_transport(transport.clone());
        transport
    }

    fn set_held(&self, session_id: &str, items: Vec<EngramHeldClaim>) {
        self.held_by_session.lock().unwrap().insert(
            session_id.to_owned(),
            EngramHeldClaims { items, omitted: 0 },
        );
    }
}

impl EngramControlTransport for SessionAwareHeldClaimsTransport {
    fn request(
        &self,
        connection: &EngramConnectionConfig,
        request: &EngramControlRequest,
        timeout: Duration,
    ) -> std::result::Result<Value, EngramTransportError> {
        if request.operation() == "work_session_read" {
            return Ok(json!({
                "project_id": self.project_id,
                "session_id": connection.session_id,
                "work_session": true,
                "capabilities": ["host_work_v1"],
            }));
        }
        self.inner.request(connection, request, timeout)
    }

    fn read_work_binding(
        &self,
        connection: &EngramConnectionConfig,
        preference: EngramBindingPreference<'_>,
        timeout: Duration,
    ) -> std::result::Result<Option<EngramControlWorkBinding>, EngramTransportError> {
        let held = self.read_held_claims(connection, timeout)?;
        Ok(select_engram_held_binding(
            held.items,
            held.omitted,
            preference,
        ))
    }

    fn read_held_claims(
        &self,
        connection: &EngramConnectionConfig,
        timeout: Duration,
    ) -> std::result::Result<EngramHeldClaims, EngramTransportError> {
        if let Some(claims) = self
            .held_by_session
            .lock()
            .unwrap()
            .get(&connection.session_id)
            .cloned()
        {
            return Ok(claims);
        }
        self.inner.read_held_claims(connection, timeout)
    }

    fn shutdown_session(&self, session_id: &str) {
        self.inner.shutdown_session(session_id);
    }
}

fn held_claim_for(
    entry: &EngramWorkSourceRoot,
    binding: Option<EngramControlWorkBinding>,
    claim_fence: i64,
) -> EngramHeldClaim {
    EngramHeldClaim {
        work_id: entry.work_id.clone(),
        short_ref: entry.short_ref.clone(),
        claim_id: entry.claim_id.clone(),
        claim_fence,
        focused: true,
        control_binding: binding,
    }
}

fn install_proof(turn: &EOCheckedTurn, entry: &EngramWorkSourceRoot, proof_kind: &str) {
    let journal = {
        let inner = turn.state.inner.lock().unwrap();
        engram_root_journal(
            &inner.engram_named_root_journal,
            &entry.store,
            &entry.claim_id,
        )
        .expect("named root journal")
        .clone()
    };
    let mut proof = retained_root_proof(&journal, proof_kind == "released");
    if proof_kind == "live" {
        proof["run"]["state"] = json!("active");
        proof["named_root"] = json!({
            "state": "bound",
            "workspace_id": entry.root,
            "generation": entry.generation,
            "named_at": entry.named_at,
        });
    }
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_reads
        .insert(entry.claim_id.clone(), proof);
}

fn own_release(
    state: &AppState,
    session_id: &str,
    entry: &EngramWorkSourceRoot,
    reason: &str,
) -> Result<EngramNamedRootReleaseResponse, ApiError> {
    state.release_own_engram_named_root(
        session_id,
        EngramNamedRootOwnReleaseRequest {
            work: entry.short_ref.clone(),
            generation: entry.generation,
            reason: reason.to_owned(),
        },
    )
}

fn clear_name(
    state: &AppState,
    session_id: &str,
    entry: &EngramWorkSourceRoot,
) -> Result<EngramSourceRootResponse, ApiError> {
    state.name_engram_source_root(
        session_id,
        EngramSourceRootRequest {
            work: entry.short_ref.clone(),
            path: None,
        },
    )
}

fn handoff_fixture(
    label: &str,
    refresh_successor: bool,
) -> (
    EOCheckedTurn,
    PathBuf,
    Arc<SessionAwareHeldClaimsTransport>,
    EngramWorkSourceRoot,
    EngramControlWorkBinding,
    String,
) {
    let (turn, tree) = root_fixture(label);
    let named = request_fixture_name(&turn, Some(&tree)).expect("initial naming");
    let (entry, initial_binding, project) = {
        let inner = turn.state.inner.lock().unwrap();
        let entry = inner.engram_work_source_roots[0].clone();
        let binding = engram_named_root_association(&inner, &entry)
            .cloned()
            .expect("canonical run association");
        let project = inner
            .sessions
            .iter()
            .find(|record| record.session.id == turn.session_id)
            .and_then(|record| record.session.project_id.clone())
            .expect("project id");
        (entry, binding, project)
    };
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry.store.project_id);
    let successor = create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);
    let mut successor_binding = initial_binding;
    successor_binding.claim_fence += 1;
    successor_binding.work_revision += 1;
    let successor_held = held_claim_for(
        &entry,
        Some(successor_binding.clone()),
        successor_binding.claim_fence,
    );
    // Handoff accepted in Engram: predecessor no longer holds the claim;
    // successor now holds it at the advanced fence while canonical run is open.
    transport.set_held(&turn.session_id, Vec::new());
    transport.set_held(&successor, vec![successor_held]);
    install_proof(&turn, &entry, "live");

    if refresh_successor {
        let refreshed = turn
            .state
            .name_engram_source_root(
                &successor,
                EngramSourceRootRequest {
                    work: entry.short_ref.clone(),
                    path: Some(Some(tree.to_string_lossy().into_owned())),
                },
            )
            .expect("successor adopts the existing generation after handoff");
        assert_eq!(refreshed.generation, named.generation);
        let retained = turn.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
        assert_eq!(retained.named_by_session, turn.session_id);
        assert_eq!(retained.claim_fence, successor_binding.claim_fence);
        return (
            turn,
            tree,
            transport,
            retained,
            successor_binding,
            successor,
        );
    }

    (turn, tree, transport, entry, successor_binding, successor)
}

#[test]
fn post_done_own_release_succeeds_before_next_turn_and_agrees_with_clear() {
    for order in ["release_then_clear", "clear_then_release"] {
        let (turn, tree) = root_fixture(&format!("post-done-{order}"));
        request_fixture_name(&turn, Some(&tree)).unwrap();
        let entry = turn.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
        let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry.store.project_id);

        // Stay inside the active turn with the cached work_binding still set,
        // modeling the exact window between `done` and the next turn opening.
        turn.begin("Active turn completes the item and immediately tidies its named root.");
        transport.set_held(&turn.session_id, Vec::new());
        install_proof(&turn, &entry, "completed");

        if order == "release_then_clear" {
            let released = own_release(&turn.state, &turn.session_id, &entry, "completed item")
                .expect("own release succeeds right after done even mid-turn");
            assert!(released.released);
            assert_eq!(
                engram_named_root_capacity(&turn.state.inner.lock().unwrap()),
                0,
                "slot is freed immediately without waiting for the next turn"
            );
            assert!(
                turn.record(|record| record.engram.work_binding.is_some()),
                "active turn's closing-observation work_binding stays intact"
            );
            let cleared = clear_name(&turn.state, &turn.session_id, &entry)
                .expect("follow-up clear agrees with the completed retirement");
            assert!(
                cleared.notice.contains("already ended by completion"),
                "{}",
                cleared.notice
            );
        } else {
            let cleared = clear_name(&turn.state, &turn.session_id, &entry)
                .expect("own clear succeeds right after done even mid-turn");
            assert!(cleared.notice.contains("completion"), "{}", cleared.notice);
            assert_eq!(
                engram_named_root_capacity(&turn.state.inner.lock().unwrap()),
                0,
                "slot is freed immediately without waiting for the next turn"
            );
            let blank_reason = own_release(&turn.state, &turn.session_id, &entry, "   ")
                .expect_err("blank reason is still rejected on already-retired root");
            assert_eq!(blank_reason.status, StatusCode::BAD_REQUEST);
            let released = own_release(&turn.state, &turn.session_id, &entry, "completed item")
                .expect("follow-up own release agrees with already-retired root");
            assert!(released.released);
            assert_eq!(released.resolution, "current_state");
            assert!(
                released.notice.contains("was already retired"),
                "{}",
                released.notice
            );
        }
    }
}

#[test]
fn post_handoff_and_done_allows_accepting_holder_or_original_namer_to_release_without_deadlock() {
    for variant in ["successor_releases", "namer_releases", "successor_clears"] {
        let (turn, _tree, transport, entry, _binding, successor) =
            handoff_fixture(&format!("post-handoff-done-{variant}"), true);
        let project = turn.record(|record| record.session.project_id.clone().unwrap());
        let bystander =
            create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);

        // Successor completes the item while still inside an active turn (stale
        // cached work_binding on successor; original named_by_session is turn.session_id).
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&successor).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
        }
        transport.set_held(&turn.session_id, Vec::new());
        transport.set_held(&successor, Vec::new());
        transport.set_held(&bystander, Vec::new());
        install_proof(&turn, &entry, "completed");

        // An unrelated session can neither release nor clear this root.
        let bystander_release = own_release(&turn.state, &bystander, &entry, "not mine")
            .expect_err("unrelated session cannot release a handoff root");
        assert_eq!(bystander_release.status, StatusCode::CONFLICT);
        assert!(
            bystander_release.message.contains("naming session"),
            "{}",
            bystander_release.message
        );
        let bystander_clear = clear_name(&turn.state, &bystander, &entry)
            .expect_err("unrelated session cannot clear a handoff root");
        assert_eq!(bystander_clear.status, StatusCode::CONFLICT);
        assert!(
            bystander_clear.message.contains("not the naming session"),
            "{}",
            bystander_clear.message
        );

        match variant {
            "successor_releases" => {
                let response = own_release(&turn.state, &successor, &entry, "completed handoff")
                    .expect("accepting holder may release its adopted generation after done");
                assert!(response.released);
                assert_eq!(
                    engram_named_root_capacity(&turn.state.inner.lock().unwrap()),
                    0
                );
                let records = engram_named_root_release_audit(&turn.state.inner.lock().unwrap());
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].requested_by.as_deref(), Some(successor.as_str()));
                // Original namer and successor clear both agree the root is already retired.
                let namer_followup = own_release(&turn.state, &turn.session_id, &entry, "cleanup")
                    .expect("original namer sees the already-retired state");
                assert!(namer_followup.released);
                assert_eq!(namer_followup.resolution, "current_state");
                let successor_clear = clear_name(&turn.state, &successor, &entry)
                    .expect("successor clear agrees the root ended by completion");
                assert!(
                    successor_clear
                        .notice
                        .contains("already ended by completion"),
                    "{}",
                    successor_clear.notice
                );
            }
            "namer_releases" => {
                let response =
                    own_release(&turn.state, &turn.session_id, &entry, "completed handoff").expect(
                        "original namer may release after done despite successor's stale cache",
                    );
                assert!(response.released);
                assert_eq!(
                    engram_named_root_capacity(&turn.state.inner.lock().unwrap()),
                    0
                );
                let successor_followup = own_release(&turn.state, &successor, &entry, "cleanup")
                    .expect("successor sees the already-retired state");
                assert!(successor_followup.released);
                assert_eq!(successor_followup.resolution, "current_state");
            }
            "successor_clears" => {
                let cleared = clear_name(&turn.state, &successor, &entry)
                    .expect("accepting holder may clear its adopted generation after done");
                assert!(cleared.notice.contains("completion"), "{}", cleared.notice);
                assert_eq!(
                    engram_named_root_capacity(&turn.state.inner.lock().unwrap()),
                    0
                );
                for caller in [&successor, &turn.session_id] {
                    let followup = own_release(&turn.state, caller, &entry, "cleanup")
                        .expect("follow-up release agrees after successor clear");
                    assert!(followup.released);
                    assert_eq!(followup.resolution, "current_state");
                }
            }
            _ => unreachable!(),
        }
    }
}

fn omit_held_claim(turn: &EOCheckedTurn, transport: &SessionAwareHeldClaimsTransport) {
    transport
        .held_by_session
        .lock()
        .unwrap()
        .get_mut(&turn.session_id)
        .unwrap()
        .omitted = 1;
}

fn set_read_claim(turn: &EOCheckedTurn, entry: &EngramWorkSourceRoot, claim: Value) {
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_reads
        .get_mut(&entry.claim_id)
        .unwrap()["claim"] = claim;
}

#[test]
fn clear_first_with_partial_held_list_supersedes_only_the_older_binding() {
    let (turn, tree, transport, entry, accepted, successor) =
        handoff_fixture("partial-list-handoff", false);
    turn.begin("Continue the former holder's turn across handoff.");
    let cached = turn.record(|record| record.engram.active_cached_work_binding().unwrap().clone());
    assert!(cached.claim_fence < accepted.claim_fence);
    omit_held_claim(&turn, &transport);
    set_read_claim(
        &turn,
        &entry,
        json!({"state": "active", "holder": successor, "fence": accepted.claim_fence}),
    );

    let metered = meter_held_reads(&turn, transport, Duration::ZERO);
    let before = root_reads(&turn);
    let clear = clear_name(&turn.state, &turn.session_id, &entry).unwrap_err();
    assert_eq!(clear.status, StatusCode::CONFLICT);
    assert!(
        clear.message.contains("still reports a binding"),
        "{}",
        clear.message
    );
    assert_eq!(metered.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(root_reads(&turn) - before, 1);
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .engram_work_source_roots
            .contains(&entry)
    );
    turn.record(|record| assert_eq!(record.engram.work_binding.as_ref(), Some(&cached)));
    let row = turn
        .state
        .engram_named_root_status()
        .into_iter()
        .find(|row| row.work_id == entry.work_id && row.claim_id == entry.claim_id)
        .expect("retained root");
    assert!(
        row.claim_binding.starts_with("superseded") && row.claim_binding.contains(&turn.session_id),
        "the exact read saw a newer claim fence after one held-list and one named-root read: {row:#?}"
    );

    let release = own_release(&turn.state, &turn.session_id, &entry, "handed off").unwrap_err();
    assert_eq!(release.status, StatusCode::CONFLICT);
    assert!(
        release.message.contains("still reports a binding")
            && release.message.contains("claim or run closed"),
        "{}",
        release.message
    );
    let adopted = turn
        .state
        .name_engram_source_root(
            &successor,
            EngramSourceRootRequest {
                work: entry.short_ref.clone(),
                path: Some(Some(tree.to_string_lossy().into_owned())),
            },
        )
        .expect("the successor can still adopt the original generation");
    assert_eq!(adopted.generation, entry.generation);
}

#[test]
fn partial_held_list_needs_an_accepted_newer_fence_to_supersede_a_binding() {
    let (turn, _tree, transport, entry, accepted, successor) =
        handoff_fixture("partial-list-uncertain", false);
    turn.begin("Keep this session active while clearing the name.");
    omit_held_claim(&turn, &transport);
    let cached = turn.record(|record| record.engram.active_cached_work_binding().unwrap().clone());
    let check_retained = |reason: &str| {
        let error = clear_name(&turn.state, &turn.session_id, &entry).unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(
            error.message.contains(reason) && error.message.contains("claim or run closed"),
            "{}",
            error.message
        );
        turn.record(|record| assert_eq!(record.engram.active_cached_work_binding(), Some(&cached)));
    };
    // The holder label alone is not evidence that this cached binding ended.
    for claim in [
        Value::Null,
        json!({"state": "active", "holder": successor}),
        json!({"state": "active", "holder": successor, "fence": cached.claim_fence}),
        json!({"state": "active", "holder": successor, "fence": cached.claim_fence - 1}),
    ] {
        set_read_claim(&turn, &entry, claim);
        check_retained("still reports a binding");
    }

    set_read_claim(
        &turn,
        &entry,
        json!({"state": "active", "fence": accepted.claim_fence}),
    );
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_read_failures
        .insert(entry.claim_id.clone());
    check_retained("claim reader timed out");
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_read_failures
        .remove(&entry.claim_id);

    let state = turn.state.clone();
    TEST_ENGRAM_DURING_ROOT_LIFECYCLE_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            state.inner.lock().unwrap().engram_work_source_roots[0].generation += 1;
        }));
    });
    check_retained("changed during canonical read");
}

#[test]
fn a_confirmed_binding_at_the_new_fence_is_current_even_for_the_same_session() {
    let (turn, _tree, transport, entry, mut refreshed, _) =
        handoff_fixture("partial-list-refresh", false);
    turn.begin("Refresh the cached claim during its lifecycle read.");
    omit_held_claim(&turn, &transport);
    let status = || {
        turn.state
            .engram_named_root_status()
            .into_iter()
            .find(|row| row.work_id == entry.work_id && row.claim_id == entry.claim_id)
            .unwrap()
            .claim_binding
    };
    let current = format!("current, active: {}", turn.session_id);
    set_read_claim(
        &turn,
        &entry,
        json!({"state": "active", "fence": refreshed.claim_fence}),
    );
    let state = turn.state.clone();
    let session_id = turn.session_id.clone();
    let during = refreshed.clone();
    TEST_ENGRAM_DURING_ROOT_LIFECYCLE_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            inner.sessions[index]
                .engram
                .set_confirmed_work_binding(during);
        }));
    });
    let clear = || {
        let error = clear_name(&turn.state, &turn.session_id, &entry).unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(
            error.message.contains("still reports a binding"),
            "{}",
            error.message
        );
    };
    clear();
    turn.record(|record| assert_eq!(record.engram.active_cached_work_binding(), Some(&refreshed)));
    assert_eq!(status(), current);

    refreshed.claim_fence += 1;
    refreshed.work_revision += 1;
    set_read_claim(
        &turn,
        &entry,
        json!({"state": "active", "holder": turn.session_id,
        "fence": refreshed.claim_fence}),
    );
    clear();
    assert_eq!(
        status(),
        format!("superseded (cached binding for {})", turn.session_id)
    );
    turn.record_mut(|record| record.engram.set_confirmed_work_binding(refreshed));
    assert_eq!(status(), current);
}

#[test]
fn accepted_handoff_before_done_clears_former_holder_status_and_gives_consistent_refusals() {
    let (turn, tree, transport, entry, mut earlier, successor) =
        handoff_fixture("accepted-handoff-pre-done", false);
    // The new holder is known to Engram before it refreshes the local name.
    set_read_claim(
        &turn,
        &entry,
        json!({"state": "active", "holder": successor}),
    );
    turn.begin("Former holder is still in its turn after the recipient accepted handoff.");

    let held_read_failure = || {
        transport
            .held_by_session
            .lock()
            .unwrap()
            .remove(&turn.session_id);
        turn.transport
            .replace_held_claims([Err(EngramTransportError::transport(
                "held list unavailable",
            ))]);
        let failed = clear_name(&turn.state, &turn.session_id, &entry).unwrap_err();
        transport.set_held(&turn.session_id, Vec::new());
        turn.transport.replace_held_claims([Ok(no_held_claims())]);
        assert_eq!(failed.status, StatusCode::BAD_GATEWAY);
        assert!(
            failed.message.contains("held list unavailable")
                && failed.message.contains(&entry.claim_id)
                && failed
                    .message
                    .contains(&format!("generation {}", entry.generation))
                && failed.message.contains("Retry when Engram can list")
                && !failed.message.contains("termal_release_named_root"),
            "{}",
            failed.message
        );
        failed.message
    };
    let active = held_read_failure();
    assert!(
        !active.contains("obsolete") && !active.contains("claim or run closed"),
        "{active}"
    );

    // An older run for this work still needs a read. Its failure says nothing
    // about the exact binding the two own routes are about to check.
    earlier.run_id = "earlier-run".to_owned();
    earlier.claim_id = "earlier-claim".to_owned();
    earlier.root_execution_id = "earlier-execution".to_owned();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let history = inner
            .engram_work_naming_history
            .iter_mut()
            .find(|h| h.store == entry.store && h.work_id == entry.work_id)
            .unwrap();
        history.retain_recovery_run(&earlier);
        history.note_unresolved_run(&earlier, "earlier reader timed out", false);
    }

    // Before successor refreshes its own name, former holder tries release and clear.
    let release_err = own_release(&turn.state, &turn.session_id, &entry, "handed off")
        .expect_err("open canonical run after handoff keeps the root for the successor");

    // Status immediately stops falsely reporting the former holder as current active.
    let rows = turn.state.engram_named_root_status();
    let row = rows
        .iter()
        .find(|row| row.work_id == entry.work_id && row.claim_id == entry.claim_id)
        .expect("retained status row");
    assert_eq!(
        row.claim_binding,
        format!("superseded (cached binding for {})", turn.session_id),
        "{row:#?}"
    );

    let clear_err = clear_name(&turn.state, &turn.session_id, &entry)
        .expect_err("former holder cannot clear a root still active under the successor");
    let check_refusal = |refusal: &ApiError| {
        assert_eq!(refusal.status, StatusCode::CONFLICT);
        let message = &refusal.message;
        assert!(
            message.contains(&format!("root generation {}", entry.generation))
                && message.contains(&entry.claim_id)
                && message.contains(&successor)
                && message.contains("Retry when a fresh Engram read")
                && message.contains("claim or run closed")
                && message.contains("binding ended or was replaced")
                && !message.contains("earlier reader timed out")
                && !message.contains("earlier-claim")
                && !message.contains("termal_name_source_root")
                && !message.contains("termal_release_named_root"),
            "{message}"
        );
    };
    check_refusal(&release_err);
    check_refusal(&clear_err);
    assert!(release_err.message.contains("still reports a binding"));
    assert!(clear_err.message.contains("still reports a binding"));

    // Neither exact read discharges the unrelated run. Remove only the
    // injected fixture state before testing the successor's ordinary refresh.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let history = inner
            .engram_work_naming_history
            .iter_mut()
            .find(|h| h.store == entry.store && h.work_id == entry.work_id)
            .unwrap();
        assert!(history.unresolved_runs.contains(&earlier));
        history.unresolved_runs.retain(|run| run != &earlier);
        if history.unresolved_runs.is_empty() {
            history.recovery_reason = None;
        }
    }

    let superseded = held_read_failure();
    assert!(
        superseded.contains("if you no longer hold this claim")
            && superseded.contains("claim or run closed")
            && superseded.matches("Retry when").count() == 1,
        "{superseded}"
    );

    // A failed refresh leaves the last matching holder as historical information only.
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_read_failures
        .insert(entry.claim_id.clone());
    for error in [
        own_release(&turn.state, &turn.session_id, &entry, "handed off").unwrap_err(),
        clear_name(&turn.state, &turn.session_id, &entry).unwrap_err(),
    ] {
        check_refusal(&error);
        assert!(
            error.message.contains("claim reader timed out")
                && error.message.contains("last reported holder"),
            "{}",
            error.message
        );
    }
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_read_failures
        .remove(&entry.claim_id);
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .engram_work_source_roots
            .contains(&entry),
        "root stays retained so successor handoff continuity is preserved"
    );

    // Successor adopts the existing generation and becomes the sole current holder.
    let refreshed = turn
        .state
        .name_engram_source_root(
            &successor,
            EngramSourceRootRequest {
                work: entry.short_ref.clone(),
                path: Some(Some(tree.to_string_lossy().into_owned())),
            },
        )
        .expect("successor adopts the retained root");
    assert_eq!(refreshed.generation, entry.generation);
    let rows = turn.state.engram_named_root_status();
    let row = rows
        .iter()
        .find(|row| row.work_id == entry.work_id && row.claim_id == entry.claim_id)
        .expect("retained status row after successor refresh");
    assert!(
        row.claim_binding.starts_with("current, ") && row.claim_binding.ends_with(&successor),
        "status reports successor as the sole current holder: {row:#?}"
    );
}

fn interrupted_handoff_release(
    label: &str,
) -> (
    EOCheckedTurn,
    EngramWorkSourceRoot,
    String,
    Arc<SessionAwareHeldClaimsTransport>,
) {
    let (mut turn, _, transport, entry, _, successor) = handoff_fixture(label, false);
    set_read_claim(
        &turn,
        &entry,
        json!({"state": "active", "holder": successor}),
    );
    turn.begin("The successor accepted while this turn was active.");

    // Interrupt the acknowledgement after the writer has received the exact
    // prepare. The identical request must continue this audit, even on refusal.
    let (tx, rx) = mpsc::channel();
    let writer = std::mem::replace(&mut turn.state.persist_tx, tx);
    let state = turn.state.clone();
    let caller = turn.session_id.clone();
    let selected = entry.clone();
    let task = NamingAuthorityWorker::spawn(&turn.state.persist_tx, move || {
        own_release(&state, &caller, &selected, "handed off")
    });
    let mut batch = PersistFenceBatch::default();
    receive_naming_authority_fence(&rx, &mut batch, &task);
    let fence = &batch.pending[0];
    let PersistFenceTarget::EngramWorkAuthority(image) = &fence.target else {
        panic!("expected a prepared authority image");
    };
    assert_eq!(image.selection.as_ref(), Some(&entry));
    assert_eq!(
        image.history.transition.as_ref().unwrap().phase,
        EngramAuthorityPhase::Prepared
    );
    assert!(matches!(
        fence.completion.poll_at(fence.completion.deadline),
        Some(Err(PersistFenceError::Deadline))
    ));
    turn.state.engram_budget_clock().notify();
    assert!(
        task.join()
            .unwrap()
            .unwrap_err()
            .is_enqueued_durability_deadline()
    );
    turn.state.persist_tx = writer;
    (turn, entry, successor, transport)
}

#[test]
fn former_holder_retry_after_an_interrupted_prepare_explains_the_live_binding() {
    let (turn, entry, successor, _) = interrupted_handoff_release("handoff-prepare-retry");
    let audit = engram_named_root_release_audit(&turn.state.inner.lock().unwrap());
    assert_eq!(audit.len(), 1);
    assert!(!audit[0].acknowledged);

    let error = own_release(&turn.state, &turn.session_id, &entry, "handed off").unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error.message.contains(&audit[0].id)
            && error.message.contains(&entry.claim_id)
            && error.message.contains(&successor)
            && error.message.contains("claim or run closed")
            && error.message.contains("binding ended or was replaced"),
        "{}",
        error.message
    );
    let inner = turn.state.inner.lock().unwrap();
    assert!(inner.engram_work_source_roots.contains(&entry));
    assert_eq!(engram_named_root_release_audit(&inner), audit);
}

#[test]
fn former_holder_retry_after_clear_keeps_the_displaced_release_audit() {
    let (turn, entry, successor, transport) = interrupted_handoff_release("handoff-clear-retry");
    let audit = engram_named_root_release_audit(&turn.state.inner.lock().unwrap());
    assert_eq!(audit.len(), 1);
    assert!(!audit[0].acknowledged);
    let clear = clear_name(&turn.state, &turn.session_id, &entry)
        .expect_err("the live successor still needs this generation");
    assert_eq!(clear.status, StatusCode::CONFLICT);
    assert!(
        clear.message.contains("still reports a binding") && clear.message.contains(&successor),
        "{}",
        clear.message
    );

    let retained_owner = || {
        let inner = turn.state.inner.lock().unwrap();
        assert!(inner.engram_work_source_roots.contains(&entry));
        assert_eq!(engram_named_root_release_audit(&inner), audit);
        inner
            .engram_work_naming_history
            .iter()
            .find(|history| history.store == entry.store && history.work_id == entry.work_id)
            .and_then(|history| history.transition.clone())
            .expect("current owner after clear")
    };
    let owner = retained_owner();
    let original = audit[0].authority_owner.as_ref().expect("prepared owner");
    assert_ne!(original, &owner.id);
    let retry = own_release(&turn.state, &turn.session_id, &entry, "handed off").unwrap_err();
    assert_eq!(retry.status, StatusCode::CONFLICT);
    assert_eq!(retained_owner(), owner);
    assert!(
        retry.message.contains(&audit[0].id)
            && retry.message.contains("released nothing")
            && retry.message.contains("cannot resume")
            && retry
                .message
                .contains("If this generation is still retained")
            && retry.message.contains("claim or run closed")
            && retry.message.contains("binding ended or was replaced")
            && !retry.message.contains(&successor)
            && !retry.message.contains("termal_name_source_root")
            && !retry.message.contains("termal_release_named_root"),
        "{}",
        retry.message
    );

    // Closure permits retirement, but cannot restore the displaced release's owner.
    transport.set_held(&successor, Vec::new());
    install_proof(&turn, &entry, "completed");
    let metered = meter_held_reads(&turn, transport, Duration::ZERO);
    let before = root_reads(&turn);
    let closed = own_release(&turn.state, &turn.session_id, &entry, "handed off").unwrap_err();
    assert_eq!(closed.status, StatusCode::CONFLICT);
    assert_eq!(closed.message, retry.message);
    assert_eq!(metered.reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(root_reads(&turn), before);
    assert_eq!(retained_owner(), owner);

    clear_name(&turn.state, &turn.session_id, &entry)
        .expect("the former holder can clear the generation after closure");
    let inner = turn.state.inner.lock().unwrap();
    assert!(!inner.engram_work_source_roots.contains(&entry));
    assert_eq!(engram_named_root_release_audit(&inner), audit);
}

#[test]
fn displaced_claim_refusals_explain_automatic_cleanup_on_both_routes() {
    let (turn, _, _, entry, _, _) = handoff_fixture("handoff-displaced", false);
    turn.begin("The run replaced the handed-off claim.");
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .root_read_errors
        .insert(
            entry.claim_id.clone(),
            json!({
                "code": "named_root_read_refused",
                "reason": "claim_not_current_for_run",
                "message": "the run has a different claim",
            }),
        );
    for error in [
        own_release(&turn.state, &turn.session_id, &entry, "handed off").unwrap_err(),
        clear_name(&turn.state, &turn.session_id, &entry).unwrap_err(),
    ] {
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(
            error
                .message
                .contains(&format!("root generation {}", entry.generation))
                && error.message.contains(&entry.claim_id)
                && error.message.contains("the run has a different claim")
                && error.message.contains("automatic cleanup")
                && error
                    .message
                    .contains("active cached binding for this claim")
                && error.message.contains("quarantined after restore")
                && !error.message.contains("Retry when a fresh Engram read"),
            "{}",
            error.message
        );
    }
    let inner = turn.state.inner.lock().unwrap();
    assert!(inner.engram_work_source_roots.contains(&entry));
    assert!(engram_named_root_release_audit(&inner).is_empty());
}

#[test]
fn live_claim_held_by_successor_is_never_released_by_former_holder_or_operator() {
    let (turn, _tree, transport, entry, _binding, successor) =
        handoff_fixture("successor-live-claim-protected", true);

    let namer_err = own_release(
        &turn.state,
        &turn.session_id,
        &entry,
        "former holder attempt",
    )
    .expect_err("former holder cannot release a root whose claim successor still holds");
    assert_eq!(namer_err.status, StatusCode::CONFLICT);
    assert!(
        namer_err.message.contains(&successor)
            && namer_err.message.contains("current binding")
            && namer_err.message.contains("claim or run closed")
            && namer_err.message.contains("binding ended or was replaced"),
        "{}",
        namer_err.message
    );
    assert!(
        !namer_err.message.contains("termal_name_source_root"),
        "former holder is not told to clear another holder's live root: {}",
        namer_err.message
    );

    let operator_err = turn
        .state
        .release_engram_named_root(
            Some("session-operator"),
            EngramNamedRootReleaseRequest {
                project_id: entry.store.project_id.clone(),
                database_path: entry.store.database_path.to_string_lossy().into_owned(),
                work_id: entry.work_id.clone(),
                claim_id: entry.claim_id.clone(),
                generation: entry.generation,
                root: entry.root.clone(),
                reason: "operator attempt".to_owned(),
                requested_by: Some("session-operator".to_owned()),
            },
        )
        .expect_err("operator cannot release a live successor claim's root");
    assert_eq!(operator_err.status, StatusCode::CONFLICT);
    assert!(
        operator_err.message.contains(&successor),
        "{}",
        operator_err.message
    );

    // Successor itself IS still pointed to termal_name_source_root omit-path because
    // it actually holds the live claim.
    let successor_err = own_release(&turn.state, &successor, &entry, "still holding")
        .expect_err("live successor holder clears via name_source_root, not release");
    assert_eq!(successor_err.status, StatusCode::CONFLICT);
    assert!(
        successor_err.message.contains("termal_name_source_root"),
        "{}",
        successor_err.message
    );

    // Offering the claim onward does not make the former holder its owner.
    transport.set_held(
        &successor,
        vec![held_claim_for(&entry, None, entry.claim_fence)],
    );
    let offered = own_release(&turn.state, &turn.session_id, &entry, "offered onward")
        .expect_err("the successor still holds the claim");
    assert_eq!(offered.status, StatusCode::CONFLICT);
    assert!(
        offered.message.contains(&successor)
            && offered
                .message
                .contains("without an active control binding")
            && offered.message.contains("claim or run closed")
            && !offered.message.contains("Cancel")
            && !offered.message.contains("termal_name_source_root"),
        "{}",
        offered.message
    );

    // A legacy row naming the work alone cannot confirm or disprove the cached hold.
    let mut incomplete = held_claim_for(&entry, None, entry.claim_fence);
    incomplete.claim_id.clear();
    transport.set_held(&successor, vec![incomplete]);
    let error = own_release(&turn.state, &turn.session_id, &entry, "check successor")
        .expect_err("incomplete held claims must keep the root");
    assert_unverified_holder_refusal(&error, &entry, &successor);

    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .engram_work_source_roots
            .contains(&entry)
    );
    assert!(engram_named_root_release_audit(&turn.state.inner.lock().unwrap()).is_empty());
}

fn assert_unverified_holder_refusal(
    error: &ApiError,
    entry: &EngramWorkSourceRoot,
    cached_session: &str,
) {
    assert_eq!(error.status, StatusCode::CONFLICT);
    let message = &error.message;
    assert!(
        message.contains(cached_session)
            && message.contains(&entry.claim_id)
            && message.contains("could not verify the cached binding")
            && message.contains("complete list of held claims")
            && message.contains("higher claim fence for the same run and claim")
            && message.contains("Retry when a fresh Engram read")
            && !message.contains("holds a current binding")
            && !message.contains("termal_name_source_root"),
        "{message}"
    );
}

#[test]
fn pending_handoff_offer_refuses_release_without_pointing_to_clear() {
    let (turn, tree) = root_fixture("pending-handoff-offer");
    request_fixture_name(&turn, Some(&tree)).unwrap();
    let entry = turn.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry.store.project_id);

    // While a handoff offer is pending (unaccepted), Engram still lists the claim
    // under the offering session with `control_binding: None`.
    transport.set_held(
        &turn.session_id,
        vec![held_claim_for(&entry, None, entry.claim_fence)],
    );

    let release_err = own_release(&turn.state, &turn.session_id, &entry, "offered handoff")
        .expect_err("pending handoff offer keeps the claim live");
    assert_eq!(release_err.status, StatusCode::CONFLICT);
    assert!(
        release_err
            .message
            .contains("without an active control binding")
            && release_err.message.contains("handoff offer"),
        "{}",
        release_err.message
    );
    assert!(
        !release_err.message.contains("termal_name_source_root"),
        "must not point to termal_name_source_root while control_binding is null: {}",
        release_err.message
    );

    let clear_err = clear_name(&turn.state, &turn.session_id, &entry)
        .expect_err("clear also refuses while control_binding is null");
    assert_eq!(clear_err.status, StatusCode::CONFLICT);
    assert!(
        !clear_err.message.contains("termal_release_named_root"),
        "{}",
        clear_err.message
    );

    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .engram_work_source_roots
            .contains(&entry)
    );
    assert!(engram_named_root_release_audit(&turn.state.inner.lock().unwrap()).is_empty());
}

#[test]
fn legacy_unassociated_root_and_empty_claim_id_rows_preserve_release_guard() {
    // Part A: legacy root without canonical run association must never lose
    // its live-claim guard based on a single session's empty held list.
    let (turn, tree) = root_fixture("legacy-guard-preserved");
    request_fixture_name(&turn, Some(&tree)).unwrap();
    let entry = turn.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry.store.project_id);
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.engram_named_root_journal.clear();
    }
    transport.set_held(&turn.session_id, Vec::new());

    let err = own_release(&turn.state, &turn.session_id, &entry, "legacy attempt")
        .expect_err("legacy unassociated root keeps live-claim refusal");
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(err.message.contains("current binding"), "{}", err.message);
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .engram_work_source_roots
            .contains(&entry)
    );
    assert!(
        turn.record(|record| record.engram.unheld_work_binding.is_none()),
        "legacy root must not mark holder unheld"
    );

    // Part B: canonical root with a legacy held row lacking claim_id is
    // treated as inconclusive and keeps the live-claim refusal.
    let (turn2, tree2) = root_fixture("empty-claim-id-inconclusive");
    request_fixture_name(&turn2, Some(&tree2)).unwrap();
    let entry2 = turn2.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
    let transport2 = SessionAwareHeldClaimsTransport::install(&turn2, &entry2.store.project_id);
    install_proof(&turn2, &entry2, "completed");
    transport2.set_held(
        &turn2.session_id,
        vec![EngramHeldClaim {
            work_id: entry2.work_id.clone(),
            short_ref: entry2.short_ref.clone(),
            claim_id: String::new(),
            claim_fence: entry2.claim_fence,
            focused: true,
            control_binding: None,
        }],
    );

    let err2 = own_release(&turn2.state, &turn2.session_id, &entry2, "inconclusive row")
        .expect_err("empty claim_id row must not prove absence");
    assert_unverified_holder_refusal(&err2, &entry2, &turn2.session_id);
    assert!(
        turn2.record(|record| record.engram.unheld_work_binding.is_none()),
        "inconclusive row must not mark holder unheld"
    );
}

#[test]
fn omit_clear_and_naming_sweep_do_not_mark_newer_concurrent_binding_unheld() {
    // Part A: concurrent higher-fence binding installed during omit-path clear's
    // off-lock held read must not be marked unheld by the stale empty read.
    let (turn, tree) = root_fixture("clear-toctou-fence");
    request_fixture_name(&turn, Some(&tree)).unwrap();
    let (entry, initial_binding) = {
        let inner = turn.state.inner.lock().unwrap();
        let entry = inner.engram_work_source_roots[0].clone();
        let binding = inner
            .sessions
            .iter()
            .find(|r| r.session.id == turn.session_id)
            .unwrap()
            .engram
            .work_binding
            .clone()
            .unwrap();
        (entry, binding)
    };
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry.store.project_id);
    transport.set_held(&turn.session_id, Vec::new());
    install_proof(&turn, &entry, "live");

    let mut newer_binding = initial_binding.clone();
    newer_binding.claim_fence += 2;
    newer_binding.work_revision += 2;
    let hook_state = turn.state.clone();
    let hook_session = turn.session_id.clone();
    let hook_newer = newer_binding.clone();
    TEST_ENGRAM_AFTER_SOURCE_ROOT_HELD_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let mut inner = hook_state.inner.lock().unwrap();
            let index = inner.find_session_index(&hook_session).unwrap();
            inner.sessions[index]
                .engram
                .set_confirmed_work_binding(hook_newer.clone());
        }));
    });

    let err = clear_name(&turn.state, &turn.session_id, &entry)
        .expect_err("live canonical run keeps the root");
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert_eq!(
        turn.record(|record| record.engram.active_cached_work_binding().cloned()),
        Some(newer_binding),
        "newer binding installed after held read must stay active"
    );

    // Part B: naming sweep must not mark a higher-fence successor in another
    // session unheld when an older-fence naming finishes.
    let (turn2, tree2, _transport2, entry2, successor_binding, successor) =
        handoff_fixture("sweep-higher-fence-safe", false);
    let mut higher_fence_binding = successor_binding.clone();
    higher_fence_binding.claim_fence += 5;
    higher_fence_binding.work_revision += 5;
    {
        let mut inner = turn2.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&successor).unwrap();
        inner.sessions[idx]
            .engram
            .set_confirmed_work_binding(higher_fence_binding.clone());
    }
    // Predecessor's older-fence refresh succeeds while successor already holds
    // a strictly higher fence cached in TermAl.
    let older_held = held_claim_for(
        &entry2,
        Some(EngramControlWorkBinding {
            claim_fence: entry2.claim_fence,
            work_revision: successor_binding.work_revision - 1,
            ..successor_binding.clone()
        }),
        entry2.claim_fence,
    );
    _transport2.set_held(&turn2.session_id, vec![older_held]);
    let _ = turn2
        .state
        .name_engram_source_root(
            &turn2.session_id,
            EngramSourceRootRequest {
                work: entry2.short_ref.clone(),
                path: Some(Some(tree2.to_string_lossy().into_owned())),
            },
        )
        .expect("older fence refresh completes");
    let successor_active = {
        let inner = turn2.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&successor).unwrap();
        inner.sessions[idx]
            .engram
            .active_cached_work_binding()
            .cloned()
    };
    assert_eq!(
        successor_active,
        Some(higher_fence_binding),
        "older-fence naming sweep must never mark a higher-fence holder unheld"
    );
}

#[test]
fn selective_unheld_clearing_preserves_other_unheld_claim_and_clears_reconfirmed_claim() {
    let (turn, tree) = root_fixture("selective-unheld-clearing");
    request_fixture_name(&turn, Some(&tree)).unwrap();
    let (entry_a, binding_a) = {
        let inner = turn.state.inner.lock().unwrap();
        let entry = inner.engram_work_source_roots[0].clone();
        let binding = inner
            .sessions
            .iter()
            .find(|r| r.session.id == turn.session_id)
            .unwrap()
            .engram
            .work_binding
            .clone()
            .unwrap();
        (entry, binding)
    };
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry_a.store.project_id);

    // Part A: re-confirming the exact same binding clears a prior unheld mark
    // so live-claim protection is restored.
    turn.record_mut(|record| record.engram.mark_work_binding_unheld(&binding_a));
    assert!(turn.record(|record| record.engram.active_cached_work_binding().is_none()));
    turn.record_mut(|record| record.engram.set_confirmed_work_binding(binding_a.clone()));
    assert_eq!(
        turn.record(|record| record.engram.active_cached_work_binding().cloned()),
        Some(binding_a.clone())
    );
    transport.set_held(
        &turn.session_id,
        vec![held_claim_for(
            &entry_a,
            Some(binding_a.clone()),
            binding_a.claim_fence,
        )],
    );
    let err = own_release(&turn.state, &turn.session_id, &entry_a, "reconfirmed live")
        .expect_err("reconfirmed live claim must be protected again");
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(err.message.contains("current binding"), "{}", err.message);

    // Part B: naming a second claim B mid-turn while active-turn work_binding
    // stays on unheld claim A must keep A's unheld marker intact.
    turn.begin("Active turn keeps claim A binding while naming claim B.");
    turn.record_mut(|record| record.engram.mark_work_binding_unheld(&binding_a));
    let mut binding_b = binding_a.clone();
    binding_b.work_id = format!("{}-second", binding_a.work_id);
    binding_b.claim_id = format!("{}-second", binding_a.claim_id);
    binding_b.run_id = format!("{}-second", binding_a.run_id);
    binding_b.root_execution_id = format!("{}-second", binding_a.root_execution_id);
    let short_ref_b = format!("{}-b", entry_a.short_ref);
    let tree_b = turn.root.join(".worktrees").join("retained-root-b");
    run_git_test_command(
        &turn.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "retained-root-b",
            tree_b.to_str().unwrap(),
        ],
    );
    turn.transport
        .enable_named_roots(&turn.session_id, &binding_b);
    transport.set_held(
        &turn.session_id,
        vec![EngramHeldClaim {
            work_id: binding_b.work_id.clone(),
            short_ref: short_ref_b.clone(),
            claim_id: binding_b.claim_id.clone(),
            claim_fence: binding_b.claim_fence,
            focused: true,
            control_binding: Some(binding_b.clone()),
        }],
    );
    turn.state
        .name_engram_source_root(
            &turn.session_id,
            EngramSourceRootRequest {
                work: short_ref_b,
                path: Some(Some(tree_b.to_string_lossy().into_owned())),
            },
        )
        .expect("mid-turn naming of claim B succeeds");
    assert_eq!(
        turn.record(|record| record.engram.unheld_work_binding.clone()),
        Some(binding_a),
        "naming claim B must not clear claim A's unheld marker"
    );
    assert!(
        turn.record(|record| record.engram.active_cached_work_binding().is_none()),
        "claim A remains marked unheld after naming claim B"
    );
}

#[test]
fn operator_pending_audit_with_bystander_requested_by_cannot_be_replayed_as_own_release() {
    let (turn, entry) = settled_root("operator-audit-spoof-guard", "completed");
    let project = turn.record(|record| record.session.project_id.clone().unwrap());
    let bystander = create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);
    let mut orphan = entry.clone();
    orphan.work_id = "orphan-work-spoof".to_owned();
    orphan.claim_id = "orphan-claim-spoof".to_owned();
    orphan.short_ref = "w-orphan-spoof".to_owned();
    orphan.named_by_session = "session-gone".to_owned();
    orphan.generation = entry.generation + 100;
    turn.state
        .inner
        .lock()
        .unwrap()
        .engram_work_source_roots
        .push(orphan.clone());

    // An operator release records caller-supplied requestedBy matching bystander's
    // session ID, and stalls before writer confirmation.
    TEST_ENGRAM_NAMED_ROOT_RELEASE_UNCONFIRMED.with(|flag| flag.set(true));
    let op_err = turn
        .state
        .release_engram_named_root(
            Some(&bystander),
            EngramNamedRootReleaseRequest {
                project_id: orphan.store.project_id.clone(),
                database_path: orphan.store.database_path.to_string_lossy().into_owned(),
                work_id: orphan.work_id.clone(),
                claim_id: orphan.claim_id.clone(),
                generation: orphan.generation,
                root: orphan.root.clone(),
                reason: "operator cleanup".to_owned(),
                requested_by: Some(bystander.clone()),
            },
        )
        .expect_err("unconfirmed operator release leaves pending audit");
    TEST_ENGRAM_NAMED_ROOT_RELEASE_UNCONFIRMED.with(|flag| flag.set(false));
    assert_eq!(op_err.status, StatusCode::INTERNAL_SERVER_ERROR);

    let bystander_err = own_release(&turn.state, &bystander, &orphan, "operator cleanup")
        .expect_err("bystander must not replay an operator audit via own-release");
    assert_eq!(bystander_err.status, StatusCode::CONFLICT);
    let records = engram_named_root_release_audit(&turn.state.inner.lock().unwrap());
    assert_eq!(records.len(), 1);
    assert!(!records[0].acknowledged);
    assert!(records[0].own_requester_session.is_none());
}

#[test]
fn post_handoff_adopter_keeps_cleanup_eligibility_after_restart() {
    let (turn, _tree, transport, entry, _binding, successor) =
        handoff_fixture("post-handoff-restart-adopter", true);
    let project = turn.record(|record| record.session.project_id.clone().unwrap());
    let bystander = create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);

    // Verify the adopter session identity was persisted on disk inside
    // `acknowledged_root_binding`.
    let saved = load_state(turn.state.persistence_path.as_path())
        .expect("load persisted state")
        .expect("state persisted");
    let persisted_ack = saved
        .engram_work_naming_history
        .iter()
        .find(|history| history.store == entry.store && history.work_id == entry.work_id)
        .and_then(|history| history.acknowledged_root_binding.as_ref())
        .expect("persisted acknowledged root binding");
    assert_eq!(
        persisted_ack.session_id.as_deref(),
        Some(successor.as_str()),
        "persisted acknowledged_root_binding must carry adopter session id"
    );

    // Simulate TermAl restart after successor called `done`: all runtime-only
    // bindings are wiped, and Engram reports empty held claims + completed run.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        for session in &mut inner.sessions {
            session.engram.work_binding = None;
            session.engram.unheld_work_binding = None;
            session.engram.named_root = None;
        }
    }
    transport.set_held(&turn.session_id, Vec::new());
    transport.set_held(&successor, Vec::new());
    transport.set_held(&bystander, Vec::new());
    install_proof(&turn, &entry, "completed");

    // Unrelated bystander is still refused.
    let bystander_err = own_release(&turn.state, &bystander, &entry, "not mine")
        .expect_err("unrelated session remains refused after restart");
    assert_eq!(bystander_err.status, StatusCode::CONFLICT);

    // Adopting successor keeps full own-release and follow-up clear eligibility
    // after restart even with runtime bindings cleared.
    let released = own_release(&turn.state, &successor, &entry, "post-restart cleanup")
        .expect("adopting successor may release after restart");
    assert!(released.released);
    assert_eq!(
        engram_named_root_capacity(&turn.state.inner.lock().unwrap()),
        0
    );
    let cleared = clear_name(&turn.state, &successor, &entry)
        .expect("adopting successor clear agrees with published completion after restart");
    assert!(
        cleared.notice.contains("already ended by completion"),
        "{}",
        cleared.notice
    );
}

fn meter_held_reads(
    turn: &EOCheckedTurn,
    inner: Arc<SessionAwareHeldClaimsTransport>,
    advance_by: Duration,
) -> Arc<ClockAdvancingHeldTransport> {
    let metered = Arc::new(ClockAdvancingHeldTransport {
        inner,
        clock: turn.state.engram_budget_clock(),
        advance_by,
        reads: std::sync::atomic::AtomicUsize::new(0),
    });
    turn.state.install_control_test_transport(metered.clone());
    metered
}

struct ClockAdvancingHeldTransport {
    inner: Arc<SessionAwareHeldClaimsTransport>,
    clock: EngramBudgetClock,
    advance_by: Duration,
    reads: std::sync::atomic::AtomicUsize,
}

impl EngramControlTransport for ClockAdvancingHeldTransport {
    fn request(
        &self,
        connection: &EngramConnectionConfig,
        request: &EngramControlRequest,
        timeout: Duration,
    ) -> std::result::Result<Value, EngramTransportError> {
        self.inner.request(connection, request, timeout)
    }

    fn read_work_binding(
        &self,
        connection: &EngramConnectionConfig,
        preference: EngramBindingPreference<'_>,
        timeout: Duration,
    ) -> std::result::Result<Option<EngramControlWorkBinding>, EngramTransportError> {
        self.inner
            .read_work_binding(connection, preference, timeout)
    }

    fn read_held_claims(
        &self,
        connection: &EngramConnectionConfig,
        timeout: Duration,
    ) -> std::result::Result<EngramHeldClaims, EngramTransportError> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = self.inner.read_held_claims(connection, timeout);
        self.clock.advance(self.advance_by);
        result
    }

    fn shutdown_session(&self, session_id: &str) {
        self.inner.shutdown_session(session_id);
    }
}

#[test]
fn holder_verification_respects_shared_budget_and_fails_closed_when_exhausted() {
    // Bridge timeout must cover the shared holder-verification budget.
    assert!(
        DelegationLongCall::NamedRootRelease.budget(Duration::ZERO)
            >= ENGRAM_NAMED_ROOT_RELEASE_FLIGHT_WAIT
                + ENGRAM_NAMED_ROOT_RELEASE_HOLDER_VERIFY_BUDGET
                + ENGRAM_NAMED_ROOT_RELEASE_AUTHORITY_BUDGET
                + ENGRAM_NAMED_ROOT_RELEASE_PERSIST_BUDGET * 2
                + ENGRAM_MIN_CALL_TIMEOUT
    );

    let (turn, _tree, base_transport, entry, successor_binding, successor) =
        handoff_fixture("holder-verify-shared-budget", false);
    // Give both predecessor and successor stale cached work_bindings so two
    // holders would need verification.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&successor).unwrap();
        inner.sessions[idx]
            .engram
            .set_confirmed_work_binding(successor_binding);
    }
    base_transport.set_held(&turn.session_id, Vec::new());
    base_transport.set_held(&successor, Vec::new());
    install_proof(&turn, &entry, "completed");

    let metered = meter_held_reads(
        &turn,
        base_transport,
        ENGRAM_NAMED_ROOT_RELEASE_HOLDER_VERIFY_BUDGET + Duration::from_secs(1),
    );

    let err = own_release(&turn.state, &turn.session_id, &entry, "slow holder scan")
        .expect_err("exhausted holder-verify budget must fail closed");
    assert_unverified_holder_refusal(&err, &entry, &successor);
    assert_eq!(
        metered.reads.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "loop must stop once the shared holder-verification budget expires"
    );
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .engram_work_source_roots
            .contains(&entry),
        "root stays retained when a cached holder remained unverified"
    );
}

#[test]
fn legacy_clear_followed_by_release_keeps_guard_and_never_points_to_clear() {
    let (turn, tree) = root_fixture("legacy-clear-then-release");
    request_fixture_name(&turn, Some(&tree)).unwrap();
    let entry = turn.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry.store.project_id);
    // Remove canonical journal to model a legacy unassociated root after handoff.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.engram_named_root_journal.clear();
    }
    transport.set_held(&turn.session_id, Vec::new());

    let clear_err = clear_name(&turn.state, &turn.session_id, &entry)
        .expect_err("legacy unassociated root cannot be cleared without canonical journal");
    assert_eq!(clear_err.status, StatusCode::CONFLICT);
    assert!(
        turn.record(|record| record.engram.unheld_work_binding.is_none()),
        "failed clear on a legacy root must not mark the cached holder unheld"
    );

    let release_err = own_release(&turn.state, &turn.session_id, &entry, "after failed clear")
        .expect_err("release after failed legacy clear must keep the live-claim guard");
    assert_eq!(release_err.status, StatusCode::CONFLICT);
    assert!(
        release_err.message.contains("current binding"),
        "{}",
        release_err.message
    );
    assert!(
        !release_err.message.contains("termal_name_source_root"),
        "unverified legacy fallback must not point to termal_name_source_root: {}",
        release_err.message
    );
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .engram_work_source_roots
            .contains(&entry)
    );
}

#[test]
fn pre_upgrade_canonical_own_audit_replays_and_preserves_reason_conflict_contract() {
    // Part A: pre-upgrade pending canonical audit written without
    // `own_requester_session` can still be resumed by the original naming session.
    let (turn, entry) = settled_root("pre-upgrade-canonical-audit", "completed");
    let project = turn.record(|record| record.session.project_id.clone().unwrap());
    let bystander = create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);

    TEST_ENGRAM_NAMED_ROOT_RELEASE_UNCONFIRMED.with(|flag| flag.set(true));
    let pending_err = own_release(&turn.state, &turn.session_id, &entry, "pre-upgrade reason")
        .expect_err("unconfirmed own canonical release leaves pending audit");
    TEST_ENGRAM_NAMED_ROOT_RELEASE_UNCONFIRMED.with(|flag| flag.set(false));
    assert_eq!(pending_err.status, StatusCode::INTERNAL_SERVER_ERROR);

    // Strip `own_requester_session` to model an audit persisted before the upgrade.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        assert_eq!(inner.engram_named_root_release_audit.len(), 1);
        assert_eq!(
            inner.engram_named_root_release_audit[0].route,
            EngramNamedRootReleaseRoute::Canonical.label()
        );
        inner.engram_named_root_release_audit[0].own_requester_session = None;
    }

    // Bystander still cannot replay it, even if requested_by matched bystander.
    let bystander_err = own_release(&turn.state, &bystander, &entry, "pre-upgrade reason")
        .expect_err("bystander cannot replay pre-upgrade canonical audit");
    assert_eq!(bystander_err.status, StatusCode::CONFLICT);

    // Original naming session replays and acknowledges its pre-upgrade canonical audit.
    let resumed = own_release(&turn.state, &turn.session_id, &entry, "pre-upgrade reason")
        .expect("original namer replays pre-upgrade canonical own-release audit");
    assert!(resumed.released);
    assert!(engram_named_root_release_audit(&turn.state.inner.lock().unwrap())[0].acknowledged);

    // Part B: replaying the exact same own audit with the unchanged reason
    // returns current_state, while changing the reason preserves the audit
    // conflict contract without mutating the recorded audit.
    let replay = own_release(&turn.state, &turn.session_id, &entry, "pre-upgrade reason")
        .expect("unchanged own canonical audit replay returns current_state");
    assert!(replay.released);
    assert_eq!(replay.resolution, "current_state");
    let changed = own_release(&turn.state, &turn.session_id, &entry, "different reason")
        .expect_err("changed reason on the requester's own audit keeps the conflict contract");
    assert_eq!(changed.status, StatusCode::CONFLICT);
    let audits = engram_named_root_release_audit(&turn.state.inner.lock().unwrap());
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].reason, "pre-upgrade reason");
}

fn create_other_store_session(turn: &EOCheckedTurn, label: &str) -> String {
    let other_root = turn.root.join(format!("other-store-{label}"));
    fs::create_dir_all(&other_root).unwrap();
    let other_root_str = other_root.to_string_lossy().into_owned();
    let mut inner = turn.state.inner.lock().unwrap();
    let template = inner
        .projects
        .first()
        .and_then(|project| project.engram.clone())
        .expect("fixture project engram settings");
    let mut other_engram = template;
    let mut other_store = other_engram
        .authority_store_key
        .clone()
        .expect("fixture authority store");
    other_store.project_id = format!("{}-other-{label}", other_store.project_id);
    other_engram.authority_store_key = Some(other_store);
    let remote_id = inner.projects[0].remote_id.clone();
    let other_project_id = inner
        .create_project(
            Some(format!("Other Store {label}")),
            other_root_str.clone(),
            remote_id,
        )
        .id
        .clone();
    assert_ne!(
        other_project_id, inner.projects[0].id,
        "other store test project must be distinct from the fixture project"
    );
    inner
        .projects
        .iter_mut()
        .find(|project| project.id == other_project_id)
        .expect("other project")
        .engram = Some(other_engram);
    let session_id = inner
        .create_session(
            Agent::Codex,
            Some("OtherStore".to_owned()),
            other_root_str,
            Some(other_project_id),
            None,
        )
        .session
        .id
        .clone();
    turn.state.commit_locked(&mut inner).unwrap();
    session_id
}

fn prepare_focus_refresh_inputs(
    state: &AppState,
    session_id: &str,
    prior_binding: &EngramControlWorkBinding,
) -> (EngramRuntimeClosingJob, EngramBindingTarget) {
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(session_id).expect("session");
    inner.sessions[index].engram.work_binding = Some(prior_binding.clone());
    inner.sessions[index].engram.named_root = Some(EngramNamedRootState::None);
    inner.sessions[index].engram.unheld_work_binding = None;
    inner.sessions[index].session.status = SessionStatus::Idle;
    let generation = inner.sessions[index].active_turn_generation;
    let scope =
        EngramRuntimeClosingScope::capture(&inner, session_id).expect("capture closing scope");
    let target = AppState::engram_source_root_target_locked(&inner, session_id)
        .expect("target resolution")
        .expect("engram target");
    let trace = EngramRuntimeObservedTurn::started("msg-focus-refresh".to_owned(), generation);
    (EngramRuntimeClosingJob::new(trace, None, scope), target)
}

#[test]
fn prospective_focus_refresh_after_handoff_invalidates_stale_former_holder_and_preserves_guards() {
    // Part A: after an accepted same-claim handoff without an explicit re-name,
    // persistence failure leaves the former holder untouched, while successful
    // prospective focus refresh marks the stale same-store former holder unheld
    // (preserving its work_binding for closing custody) so listing and
    // automatic reclamation select the successor even while the former holder
    // is busy.
    let (mut turn, _tree, _transport, entry, successor_binding, successor) =
        handoff_fixture("focus-refresh-handoff-stale-holder", false);
    let project = turn.record(|record| record.session.project_id.clone().unwrap());
    let initial_binding = turn
        .record(|record| record.engram.work_binding.clone())
        .expect("former holder cached binding");
    let mut prior_other_binding = initial_binding.clone();
    prior_other_binding.work_id = format!("{}-prior", initial_binding.work_id);
    prior_other_binding.claim_id = format!("{}-prior", initial_binding.claim_id);
    prior_other_binding.run_id = format!("{}-prior", initial_binding.run_id);
    prior_other_binding.root_execution_id = format!("{}-prior", initial_binding.root_execution_id);

    let unrelated_claim_session =
        create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);
    let mut unrelated_binding = initial_binding.clone();
    unrelated_binding.work_id = format!("{}-unrelated", initial_binding.work_id);
    unrelated_binding.claim_id = format!("{}-unrelated", initial_binding.claim_id);
    unrelated_binding.run_id = format!("{}-unrelated", initial_binding.run_id);
    unrelated_binding.root_execution_id =
        format!("{}-unrelated", initial_binding.root_execution_id);
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[former_idx].session.status = SessionStatus::Active;
        let unrelated_idx = inner.find_session_index(&unrelated_claim_session).unwrap();
        inner.sessions[unrelated_idx]
            .engram
            .set_confirmed_work_binding(unrelated_binding.clone());
    }

    turn.state
        .select_test_engram_budget_clock(EngramBudgetClock::scripted());
    let (job, target) = prepare_focus_refresh_inputs(&turn.state, &successor, &prior_other_binding);
    let deadline = target.budget_clock.now() + Duration::from_secs(30);

    // Persistence failure must roll back the successor and leave the former
    // holder's cached binding untouched.
    let real_persistence_path = turn.state.persistence_path.clone();
    turn.state.shutdown_persist_blocking();
    turn.state.persistence_path = Arc::new(turn.root.clone());
    let persist_err = turn
        .state
        .refresh_runtime_observation_focus(&successor, &job, &target, &successor_binding, deadline)
        .expect_err("focus refresh must fail when session persistence fails");
    assert_eq!(persist_err.status, StatusCode::INTERNAL_SERVER_ERROR);
    {
        let inner = turn.state.inner.lock().unwrap();
        let succ_idx = inner.find_session_index(&successor).unwrap();
        assert_eq!(
            inner.sessions[succ_idx].engram.work_binding.as_ref(),
            Some(&prior_other_binding),
            "successor binding rolls back on persistence failure"
        );
        assert_eq!(
            inner.sessions[succ_idx].engram.named_root,
            Some(EngramNamedRootState::None),
            "successor named_root rolls back on persistence failure"
        );
        let former_idx = inner.find_session_index(&turn.session_id).unwrap();
        assert!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "former holder must not be marked unheld when persistence fails"
        );
    }

    // Restore working persistence and run the prospective focus refresh.
    turn.state.persistence_path = real_persistence_path;
    turn.state
        .refresh_runtime_observation_focus(&successor, &job, &target, &successor_binding, deadline)
        .expect("prospective focus refresh succeeds after handoff without explicit re-name");

    {
        let inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&turn.session_id).unwrap();
        let succ_idx = inner.find_session_index(&successor).unwrap();
        let unrelated_idx = inner.find_session_index(&unrelated_claim_session).unwrap();
        assert_eq!(
            inner.sessions[succ_idx].engram.active_cached_work_binding(),
            Some(&successor_binding)
        );
        assert_eq!(
            inner.sessions[former_idx].engram.work_binding.as_ref(),
            Some(&initial_binding),
            "former holder keeps work_binding for active-turn closing custody"
        );
        assert_eq!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .as_ref(),
            Some(&initial_binding),
            "former holder's stale fence is marked unheld after successor publication"
        );
        assert!(
            inner.sessions[former_idx]
                .engram
                .active_cached_work_binding()
                .is_none()
        );
        assert!(
            inner.sessions[unrelated_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "unrelated claim in the same store remains untouched"
        );
        assert_eq!(
            engram_named_root_current_owner(&inner, &entry).as_deref(),
            Some(successor.as_str()),
            "automatic reclamation owner must select the successor, not the stale former holder"
        );
    }
    let rows = turn.state.engram_named_root_status();
    let row = rows
        .iter()
        .find(|row| row.claim_id == entry.claim_id && row.generation == entry.generation)
        .expect("named root status row");
    assert_eq!(
        row.claim_binding,
        format!("current, idle: {successor}"),
        "status listing must report the successor rather than the busy former holder"
    );
    assert_eq!(
        row.reclamation, "planned: eligible for the automatic pass",
        "reclamation must not skip because the stale former holder is busy"
    );
    // Live-claim protection stays intact against the successor's live hold.
    let live_err = own_release(&turn.state, &turn.session_id, &entry, "still held")
        .expect_err("live successor claim must still block release");
    assert_eq!(live_err.status, StatusCode::CONFLICT);
    assert!(
        live_err.message.contains(&successor),
        "live-claim refusal should identify successor {successor}, got: {}",
        live_err.message
    );

    // Part B: higher-fence same-claim holders and unrelated-store holders are
    // never marked unheld by prospective focus refresh.
    let (turn_b, _tree_b, _transport_b, _entry_b, successor_binding_b, successor_b) =
        handoff_fixture("focus-refresh-guards", false);
    let project_b = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let initial_binding_b = turn_b
        .record(|record| record.engram.work_binding.clone())
        .expect("former holder cached binding");
    let mut prior_other_b = initial_binding_b.clone();
    prior_other_b.work_id = format!("{}-prior-b", initial_binding_b.work_id);
    prior_other_b.claim_id = format!("{}-prior-b", initial_binding_b.claim_id);
    prior_other_b.run_id = format!("{}-prior-b", initial_binding_b.run_id);
    prior_other_b.root_execution_id = format!("{}-prior-b", initial_binding_b.root_execution_id);

    let higher_fence_session =
        create_test_project_session(&turn_b.state, Agent::Codex, &project_b, &turn_b.root);
    let mut higher_binding = successor_binding_b.clone();
    higher_binding.claim_fence += 1;
    let other_store_session = create_other_store_session(&turn_b, "focus");
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let higher_idx = inner.find_session_index(&higher_fence_session).unwrap();
        inner.sessions[higher_idx]
            .engram
            .set_confirmed_work_binding(higher_binding.clone());
        let other_store_idx = inner.find_session_index(&other_store_session).unwrap();
        inner.sessions[other_store_idx]
            .engram
            .set_confirmed_work_binding(initial_binding_b.clone());
    }

    turn_b
        .state
        .select_test_engram_budget_clock(EngramBudgetClock::scripted());
    let (job_b, target_b) =
        prepare_focus_refresh_inputs(&turn_b.state, &successor_b, &prior_other_b);
    let deadline_b = target_b.budget_clock.now() + Duration::from_secs(30);
    turn_b
        .state
        .refresh_runtime_observation_focus(
            &successor_b,
            &job_b,
            &target_b,
            &successor_binding_b,
            deadline_b,
        )
        .expect("prospective focus refresh succeeds");
    {
        let inner = turn_b.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&turn_b.session_id).unwrap();
        let higher_idx = inner.find_session_index(&higher_fence_session).unwrap();
        let other_store_idx = inner.find_session_index(&other_store_session).unwrap();
        assert_eq!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .as_ref(),
            Some(&initial_binding_b),
            "older same-store holder is marked unheld"
        );
        assert!(
            inner.sessions[higher_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "strictly higher fence must never be marked unheld"
        );
        assert!(
            inner.sessions[other_store_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "unrelated store must never be marked unheld"
        );
    }
}

fn setup_continuation_promotion_fixture(
    label: &str,
) -> (
    EOCheckedTurn,
    Arc<SessionAwareHeldClaimsTransport>,
    EngramWorkSourceRoot,
    EngramControlWorkBinding,
    EngramControlWorkBinding,
    String,
    String,
) {
    let (turn, tree) = root_fixture(label);
    request_fixture_name(&turn, Some(&tree)).expect("initial naming");
    let (entry, successor_binding, project) = {
        let inner = turn.state.inner.lock().unwrap();
        let entry = inner.engram_work_source_roots[0].clone();
        let binding = engram_named_root_association(&inner, &entry)
            .cloned()
            .expect("canonical run association");
        let project = inner
            .sessions
            .iter()
            .find(|record| record.session.id == turn.session_id)
            .and_then(|record| record.session.project_id.clone())
            .expect("project id");
        (entry, binding, project)
    };
    let mut former_binding = successor_binding.clone();
    former_binding.claim_fence = successor_binding.claim_fence.saturating_sub(1);
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry.store.project_id);
    let former_holder =
        create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);
    // Place the stale former holder ahead of the successor in `inner.sessions`
    // so naive first-match scans select the former holder unless invalidated.
    let cont_prompt_id = {
        let mut inner = turn.state.inner.lock().unwrap();
        let former_pos = inner.find_session_index(&former_holder).unwrap();
        let mut former_record = inner.sessions.remove(former_pos);
        former_record.session.status = SessionStatus::Active;
        former_record
            .engram
            .set_confirmed_work_binding(former_binding.clone());
        inner.sessions.insert(0, former_record);

        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        let cont_id = inner.next_message_id();
        let continuation = EngramNamedRootContinuation {
            store: entry.store.clone(),
            work_id: entry.work_id.clone(),
            work_ref: entry.short_ref.clone(),
            claim_id: entry.claim_id.clone(),
            claim_fence: entry.claim_fence,
            generation: entry.generation,
            root: entry.root.clone(),
            origin_turn_ref: "turn-origin-cont".to_owned(),
            wait_for_turn_ref: None,
            kind: EngramNamedRootContinuationKind::OpenNamedRoot,
        };
        let record = inner.session_mut_by_index(succ_idx).unwrap();
        record.session.status = SessionStatus::Idle;
        record.engram.unadmitted_active_turn = None;
        record.engram.work_binding = None;
        record.engram.named_root = None;
        record.engram.unheld_work_binding = None;
        record.engram.pending_naming_selection = None;
        record.queued_prompts.push_back(QueuedPromptRecord {
            source: QueuedPromptSource::Orchestrator,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                id: cont_id.clone(),
                timestamp: stamp_now(),
                text: "Continue in named root after reload.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            engram_waiting: false,
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
        });
        record
            .engram
            .named_root_continuations
            .insert(cont_id.clone(), continuation);
        sync_pending_prompts(record);
        turn.state.commit_locked(&mut inner).unwrap();
        cont_id
    };
    transport.set_held(&former_holder, Vec::new());
    transport.set_held(
        &turn.session_id,
        vec![held_claim_for(
            &entry,
            Some(successor_binding.clone()),
            successor_binding.claim_fence,
        )],
    );
    (
        turn,
        transport,
        entry,
        former_binding,
        successor_binding,
        former_holder,
        cont_prompt_id,
    )
}

#[test]
fn acceptance_continuation_promotion_invalidates_stale_former_holder_and_preserves_dry_run_and_rollback()
 {
    let (mut turn, _transport, entry, former_binding, successor_binding, former_holder, cont_id) =
        setup_continuation_promotion_fixture("continuation-handoff-stale-holder");
    let project = turn.record(|record| record.session.project_id.clone().unwrap());
    let unrelated_claim_session =
        create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);
    let mut unrelated_binding = successor_binding.clone();
    unrelated_binding.work_id = format!("{}-unrelated", successor_binding.work_id);
    unrelated_binding.claim_id = format!("{}-unrelated", successor_binding.claim_id);
    unrelated_binding.run_id = format!("{}-unrelated", successor_binding.run_id);
    unrelated_binding.root_execution_id =
        format!("{}-unrelated", successor_binding.root_execution_id);
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&unrelated_claim_session).unwrap();
        inner.sessions[idx]
            .engram
            .set_confirmed_work_binding(unrelated_binding);
    }

    // 1. Dry-run readiness probe must NOT mark the stale former holder unheld
    // or leave any tentative binding installed on the successor.
    let check = turn
        .state
        .check_named_root_continuation_for_dispatch_off_lock(&turn.session_id, &cont_id);
    assert_eq!(
        check,
        NamedRootContinuationDispatchCheck::Ready(successor_binding.clone())
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&former_holder).unwrap();
        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        assert!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "dry-run probe must never invalidate another session's binding"
        );
        assert!(inner.sessions[succ_idx].engram.work_binding.is_none());
    }

    // 2a. Turn-start failure during continuation opening must roll back
    // `unheld_work_binding` and leave the stale former holder untouched.
    let original_agent = {
        let mut inner = turn.state.inner.lock().unwrap();
        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        let original_agent = inner.sessions[succ_idx].session.agent;
        inner.sessions[succ_idx].engram.work_binding = Some(successor_binding.clone());
        inner.sessions[succ_idx].engram.named_root = Some(EngramNamedRootState::Bound {
            workspace_id: entry.root.clone(),
            generation: entry.generation as i64,
            named_at: entry.named_at.clone(),
        });
        inner.sessions[succ_idx].engram.unheld_work_binding = Some(successor_binding.clone());
        inner.sessions[succ_idx].session.agent = match original_agent {
            Agent::Claude => Agent::Codex,
            _ => Agent::Claude,
        };
        original_agent
    };
    let start_err = match turn
        .state
        .dispatch_next_queued_turn_with_prompt(&turn.session_id, false)
    {
        Err(err) => err,
        Ok(_) => panic!("continuation promotion must fail when turn start rejects runtime"),
    };
    assert!(
        start_err
            .to_string()
            .contains("failed to dispatch queued prompt"),
        "{start_err:#}"
    );
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&former_holder).unwrap();
        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        assert!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "former holder must stay untouched when continuation turn start fails"
        );
        assert_eq!(
            inner.sessions[succ_idx].engram.unheld_work_binding.as_ref(),
            Some(&successor_binding),
            "successor unheld_work_binding must roll back when turn start fails"
        );
        inner.sessions[succ_idx].session.agent = original_agent;
    }

    // 2b. Persistence failure during promotion must roll back the successor
    // (including its prior unheld marker) and leave the former holder untouched.
    let real_persistence_path = turn.state.persistence_path.clone();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[succ_idx].engram.work_binding = Some(successor_binding.clone());
        inner.sessions[succ_idx].engram.named_root = Some(EngramNamedRootState::Bound {
            workspace_id: entry.root.clone(),
            generation: entry.generation as i64,
            named_at: entry.named_at.clone(),
        });
        inner.sessions[succ_idx].engram.unheld_work_binding = Some(successor_binding.clone());
    }
    turn.state.shutdown_persist_blocking();
    turn.state.persistence_path = Arc::new(turn.root.clone());
    let persist_err = match turn
        .state
        .dispatch_next_queued_turn_with_prompt(&turn.session_id, false)
    {
        Err(err) => err,
        Ok(_) => panic!("continuation promotion must fail when session delta persistence fails"),
    };
    assert!(
        persist_err
            .to_string()
            .contains("failed to persist the promoted queue head"),
        "{persist_err:#}"
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&former_holder).unwrap();
        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        assert!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "former holder must stay untouched when continuation persistence rolls back"
        );
        assert_eq!(
            inner.sessions[succ_idx].engram.unheld_work_binding.as_ref(),
            Some(&successor_binding),
            "successor unheld_work_binding must roll back on persistence failure"
        );
    }

    // Restore persistence and reloaded successor state, then promote durably.
    turn.state.persistence_path = real_persistence_path;
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[succ_idx].engram.work_binding = None;
        inner.sessions[succ_idx].engram.named_root = None;
        inner.sessions[succ_idx].engram.unheld_work_binding = None;
    }
    let promoted = turn
        .state
        .dispatch_next_queued_turn_with_prompt(&turn.session_id, false)
        .expect("continuation promotion succeeds once persistence is healthy")
        .expect("queued continuation is promoted");
    assert!(promoted.is_named_root_continuation);
    assert_eq!(promoted.queued.pending_prompt.id, cont_id);

    {
        let mut inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&former_holder).unwrap();
        let succ_idx = inner.find_session_index(&turn.session_id).unwrap();
        let unrelated_idx = inner.find_session_index(&unrelated_claim_session).unwrap();
        assert_eq!(
            inner.sessions[succ_idx].engram.active_cached_work_binding(),
            Some(&successor_binding)
        );
        assert_eq!(
            inner.sessions[former_idx].engram.work_binding.as_ref(),
            Some(&former_binding),
            "former holder keeps work_binding for active-turn closing custody"
        );
        assert_eq!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .as_ref(),
            Some(&former_binding),
            "durable continuation promotion marks stale same-store former holder unheld"
        );
        assert!(
            inner.sessions[unrelated_idx]
                .engram
                .unheld_work_binding
                .is_none()
        );
        // Simulate the promoted turn finishing while the former holder stays busy.
        inner.sessions[succ_idx].session.status = SessionStatus::Idle;
        assert_eq!(
            engram_named_root_current_owner(&inner, &entry).as_deref(),
            Some(turn.session_id.as_str()),
            "automatic reclamation owner selects the successor after continuation promotion"
        );
    }
    let rows = turn.state.engram_named_root_status();
    let row = rows
        .iter()
        .find(|row| row.claim_id == entry.claim_id && row.generation == entry.generation)
        .expect("named root status row");
    assert_eq!(
        row.claim_binding,
        format!("current, idle: {}", turn.session_id)
    );
    assert_eq!(row.reclamation, "planned: eligible for the automatic pass");

    // 3. Higher fences and unrelated stores stay untouched on continuation promotion.
    let (turn_b, _transport_b, _entry_b, former_binding_b, successor_binding_b, former_b, _) =
        setup_continuation_promotion_fixture("continuation-handoff-guards");
    let project_b = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let higher_fence_session =
        create_test_project_session(&turn_b.state, Agent::Codex, &project_b, &turn_b.root);
    let mut higher_binding = successor_binding_b.clone();
    higher_binding.claim_fence += 1;
    let other_store_session = create_other_store_session(&turn_b, "cont");
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let higher_idx = inner.find_session_index(&higher_fence_session).unwrap();
        inner.sessions[higher_idx]
            .engram
            .set_confirmed_work_binding(higher_binding);
        let other_store_idx = inner.find_session_index(&other_store_session).unwrap();
        inner.sessions[other_store_idx]
            .engram
            .set_confirmed_work_binding(former_binding_b.clone());
    }
    let promoted_b = turn_b
        .state
        .dispatch_next_queued_turn_with_prompt(&turn_b.session_id, false)
        .expect("guard continuation promotion succeeds")
        .expect("guard continuation promoted");
    assert!(promoted_b.is_named_root_continuation);
    {
        let inner = turn_b.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&former_b).unwrap();
        let higher_idx = inner.find_session_index(&higher_fence_session).unwrap();
        let other_store_idx = inner.find_session_index(&other_store_session).unwrap();
        assert_eq!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .as_ref(),
            Some(&former_binding_b)
        );
        assert!(
            inner.sessions[higher_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "strictly higher fence must never be marked unheld on continuation promotion"
        );
        assert!(
            inner.sessions[other_store_idx]
                .engram
                .unheld_work_binding
                .is_none(),
            "unrelated store must never be marked unheld on continuation promotion"
        );
    }
}

#[test]
fn unsent_human_promotion_retain_preserves_concurrent_unheld_marker() {
    let (turn, tree, _transport, entry, successor_binding, successor) =
        handoff_fixture("human-retain-preserves-unheld", false);
    turn.state
        .select_test_engram_budget_clock(EngramBudgetClock::scripted());
    let initial_binding = turn
        .record(|record| record.engram.work_binding.clone())
        .expect("former holder cached binding");
    let mut prior_other_binding = initial_binding.clone();
    prior_other_binding.work_id = format!("{}-prior", initial_binding.work_id);
    prior_other_binding.claim_id = format!("{}-prior", initial_binding.claim_id);
    prior_other_binding.run_id = format!("{}-prior", initial_binding.run_id);
    prior_other_binding.root_execution_id = format!("{}-prior", initial_binding.root_execution_id);

    // Promote a queued human prompt on the former holder (`turn.session_id`)
    // before the successor publishes its confirmed hold, capturing a
    // `QueuePromotionSnapshot` whose `unheld_work_binding` is `None`.
    let (started_human, unsent) = {
        let mut inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&turn.session_id).unwrap();
        let prompt_id = inner.next_message_id();
        let queued = QueuedPromptRecord {
            source: QueuedPromptSource::Human,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                id: prompt_id.clone(),
                timestamp: stamp_now(),
                text: "Human prompt promoted before handoff refresh.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            engram_waiting: false,
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
        };
        inner.sessions[former_idx]
            .queued_prompts
            .push_back(queued.clone());
        sync_pending_prompts(&mut inner.sessions[former_idx]);
        let snapshot = inner.sessions[former_idx].capture_queue_promotion_snapshot();
        assert!(snapshot.unheld_work_binding.is_none());
        let engram_mcp = engram_mcp_runtime_config_for_session_locked(&inner, &turn.session_id);
        let project_env = project_environment_for_session_locked(&inner, &turn.session_id);
        let mut started = turn
            .state
            .start_turn_on_record_with_environment(
                inner.session_mut_by_index(former_idx).unwrap(),
                prompt_id.clone(),
                queued.pending_prompt.text.clone(),
                Vec::new(),
                None,
                None,
                engram_mcp,
                false,
                project_env,
                false,
            )
            .expect("start human turn on former holder");
        started.dispatch.set_human_prompt_id(prompt_id.clone());
        let record = &mut inner.sessions[former_idx];
        record.human_prompt_turn = Some(HumanPromptTurn {
            prompt_id: prompt_id.clone(),
            generation: record.active_turn_generation,
        });
        record.queued_prompts[0].engram_ordinary_handoff = true;
        mark_prompt_delivery_promoted(
            record,
            &queued,
            &mut started.dispatch,
            &prompt_id,
            &turn.state.server_instance_id,
        );
        sync_pending_prompts(record);
        let unsent = crate::prompt_queue::UnsentHumanPromotion::capture(record, snapshot, &queued)
            .expect("capture unsent human promotion");
        crate::engram::turn_checks::EngramHost::turn_started(&mut inner, former_idx);
        (
            StartedQueuedTurn {
                dispatch: started.dispatch,
                queued,
                is_native_wait: false,
                is_named_root_continuation: false,
            },
            unsent,
        )
    };

    // The watcher can install the named root while persistence is pending.
    let mut changes = WorkspacePendingChanges::default();
    changes.live_watch_roots = Some(Arc::clone(
        &turn.state.inner.lock().unwrap().workspace_watch_live_roots,
    ));
    let pending = Mutex::new(changes);
    let mut snapshot = WorkspaceWatchSnapshot::default();
    let now = std::time::Instant::now();
    let watched = normalize_user_facing_path(&fs::canonicalize(&tree).unwrap());
    assert!(snapshot.refresh(&turn.state, &pending, now));
    assert!(snapshot.roots.contains(&watched));

    // While the former holder is Active between human promotion and its
    // persistence confirmation, the successor publishes its confirmed hold via
    // prospective focus refresh, marking the former holder's stale fence unheld.
    let (job, target) = prepare_focus_refresh_inputs(&turn.state, &successor, &prior_other_binding);
    let deadline = target.budget_clock.now() + Duration::from_secs(30);
    turn.state
        .refresh_runtime_observation_focus(&successor, &job, &target, &successor_binding, deadline)
        .expect("successor focus refresh marks active former holder unheld");
    assert_eq!(
        turn.record(|record| record.engram.unheld_work_binding.clone()),
        Some(initial_binding.clone())
    );

    // Retaining the unsent human promotion after a persistence deadline must
    // preserve the concurrent unheld marker instead of restoring stale `None`.
    assert!(
        turn.state
            .retain_unsent_human_promotion(&turn.session_id, &started_human, unsent, false),
        "unsent human promotion retain should apply"
    );
    assert!(snapshot.refresh(&turn.state, &pending, now));
    assert!(!snapshot.roots.contains(&watched));
    {
        let inner = turn.state.inner.lock().unwrap();
        let former_idx = inner.find_session_index(&turn.session_id).unwrap();
        assert_eq!(
            inner.sessions[former_idx].engram.work_binding.as_ref(),
            Some(&initial_binding),
            "current work_binding stays intact on human retain"
        );
        assert_eq!(
            inner.sessions[former_idx]
                .engram
                .unheld_work_binding
                .as_ref(),
            Some(&initial_binding),
            "concurrent unheld_work_binding marker must not be overwritten by promotion snapshot"
        );
        assert!(
            inner.sessions[former_idx]
                .engram
                .active_cached_work_binding()
                .is_none()
        );
        assert_eq!(
            engram_named_root_current_owner(&inner, &entry).as_deref(),
            Some(successor.as_str())
        );
    }
    let rows = turn.state.engram_named_root_status();
    let row = rows
        .iter()
        .find(|row| row.claim_id == entry.claim_id && row.generation == entry.generation)
        .expect("named root status row");
    assert_eq!(row.claim_binding, format!("current, idle: {successor}"));
    assert_eq!(row.reclamation, "planned: eligible for the automatic pass");
}
