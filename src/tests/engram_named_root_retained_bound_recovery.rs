// Deterministic regressions for recovering a retained pending Bound intent
// when the focused current claim owner reopens a turn whose active association
// still points at a previous item, after a claim-fence renewal and/or restart.
// Owns: focused-owner retained-Bound retry, restart persistence of original
// key and reporter identity, orphaned-intent authoritative read under an active
// turn on another item, unproven identity/key refusals, negative controls, and
// exact-recovery refusal classification.
use super::*;

struct CrossItemPendingBound {
    claimed: EOCheckedTurn,
    label_y: String,
    worktree_y: PathBuf,
    binding_x: EngramControlWorkBinding,
    root_x: EngramNamedRootState,
    original_event: EngramNamedRootEvent,
    original_bind_request: Value,
    original_fence: i64,
    recovered_fence: i64,
}

impl CrossItemPendingBound {
    /// Creates a session that:
    /// 1. Named worktree Y at `original_fence`, leaving a durable pending Bound
    ///    intent in the journal (either committed remotely with a lost reply,
    ///    or refused remotely so it never committed).
    /// 2. Round-trips the persisted journal/watermark through `PersistedState`
    ///    (simulating a host restart).
    /// 3. Renews claim Y's fence to `recovered_fence` (same claim, run and
    ///    root execution).
    /// 4. Opens an active turn associated with another item X (`binding_x` and
    ///    `root_x`), while Engram focus has moved to Y.
    fn setup(tag: &str, committed_remotely: bool) -> Self {
        let label_y = format!("rb-{tag}");
        let claimed = EOCheckedTurn::idle(&label_y, true);
        let worktree_y = naming_worktree(&claimed.root);
        let initial_binding_y = naming_claim(&label_y).items[0]
            .control_binding
            .clone()
            .unwrap();
        let original_fence = initial_binding_y.claim_fence;
        let recovered_fence = original_fence + 4;
        {
            let mut guard = claimed.transport.named_roots.lock().unwrap();
            let model = guard.as_mut().unwrap();
            model
                .claim_fences
                .insert(initial_binding_y.claim_id.clone(), original_fence);
            if committed_remotely {
                model.lose_next_reply = true;
            } else {
                model.refuse_next = true;
            }
        }
        let first_err = request_naming(
            &claimed,
            &label_y,
            Some(&worktree_y),
            vec![naming_claim(&label_y)],
        )
        .unwrap_err();
        if committed_remotely {
            assert!(
                first_err.message.contains("exact intent is retained"),
                "{first_err:?}"
            );
        } else {
            assert!(
                first_err.message.contains("named_root_binding_refused"),
                "{first_err:?}"
            );
        }
        let original_bind_request = claimed
            .transport
            .requests()
            .into_iter()
            .find(|r| r.request["operation"] == "named_root_bind")
            .expect("initial bind request recorded")
            .request;

        // Round-trip journal and generation watermark through PersistedState
        // (simulating a host restart) and confirm the exact pending intent,
        // reporter identity, and original idempotency key survive intact.
        let (persisted, original_event) = {
            let inner = claimed.state.inner.lock().unwrap();
            assert!(
                inner.engram_work_source_roots.is_empty(),
                "unconfirmed bind must not install a local selection"
            );
            let event = inner
                .engram_named_root_journal
                .iter()
                .find_map(|journal| journal.pending.clone())
                .expect("pending Bound retained");
            (
                serde_json::to_vec(&PersistedState::from_inner(&inner)).unwrap(),
                event,
            )
        };
        let restored: PersistedState = serde_json::from_slice(&persisted).unwrap();
        let restored = restored.into_inner().unwrap();
        {
            let mut inner = claimed.state.inner.lock().unwrap();
            inner.engram_named_root_journal = restored.engram_named_root_journal;
            inner.engram_source_root_generation = restored.engram_source_root_generation;
            let reloaded = inner
                .engram_named_root_journal
                .iter()
                .find_map(|journal| journal.pending.clone())
                .expect("pending Bound survives restart");
            assert_eq!(reloaded, original_event);
            assert_eq!(reloaded.reporter, claimed.session_id);
            assert_eq!(
                serde_json::to_value(reloaded.request().unwrap()).unwrap(),
                original_bind_request
            );
        }

        // Renew Y's claim fence in Engram without releasing or changing run/root_execution.
        {
            let mut guard = claimed.transport.named_roots.lock().unwrap();
            let model = guard.as_mut().unwrap();
            model
                .claim_fences
                .insert(initial_binding_y.claim_id.clone(), recovered_fence);
        }

        // Put the session into a new active turn whose local association still
        // points at an earlier item X (because closing focus refresh refused
        // while Y's journal required reconciliation).
        let binding_x = test_control_work_binding(&format!("eo-check-prev-{tag}"), 1);
        let root_x = EngramNamedRootState::Bound {
            workspace_id: "\\\\?\\C:\\previous\\item-x".to_owned(),
            generation: 1,
            named_at: "2026-12-14T00:00:00.000Z".to_owned(),
        };
        claimed.record_mut(|record| {
            record.session.status = SessionStatus::Active;
            record.active_turn_generation = record.active_turn_generation.saturating_add(1);
            record.engram.work_binding = Some(binding_x.clone());
            record.engram.named_root = Some(root_x.clone());
            let generation = record.active_turn_generation;
            record.engram.unadmitted_active_turn = Some(EngramRuntimeObservedTurn {
                host_turn_ref: format!("runtime-turn-{tag}"),
                adopted_at: "2026-12-15T01:00:00.000Z".to_owned(),
                notice_message_id: format!("msg-{tag}"),
                generation,
                commands: Vec::new(),
                observed_outcome: None,
                source_attribution_uncertain: false,
                opening_root: None,
                opening_prepared: true,
                opening_scope: None,
            });
        });

        Self {
            claimed,
            label_y,
            worktree_y,
            binding_x,
            root_x,
            original_event,
            original_bind_request,
            original_fence,
            recovered_fence,
        }
    }

    fn held_claims(&self, y_focused: bool, x_focused: bool) -> EngramHeldClaims {
        let mut y = naming_claim(&self.label_y).items.pop().unwrap();
        y.claim_fence = self.recovered_fence;
        y.focused = y_focused;
        y.control_binding.as_mut().unwrap().claim_fence = self.recovered_fence;
        let x = EngramHeldClaim {
            work_id: self.binding_x.work_id.clone(),
            short_ref: format!("w-prev-{}", self.label_y),
            claim_id: self.binding_x.claim_id.clone(),
            claim_fence: self.binding_x.claim_fence,
            focused: x_focused,
            control_binding: Some(self.binding_x.clone()),
        };
        EngramHeldClaims {
            items: vec![y, x],
            omitted: 0,
        }
    }

    fn retry_naming_with(
        &self,
        reads: Vec<EngramHeldClaims>,
    ) -> Result<EngramSourceRootResponse, ApiError> {
        request_naming(&self.claimed, &self.label_y, Some(&self.worktree_y), reads)
    }

    fn bind_requests(&self) -> Vec<Value> {
        self.claimed
            .transport
            .requests()
            .into_iter()
            .filter(|r| r.request["operation"] == "named_root_bind")
            .map(|r| r.request)
            .collect()
    }

    fn assert_active_turn_still_on_x(&self) {
        let inner = self.claimed.state.inner.lock().unwrap();
        let index = inner.find_session_index(&self.claimed.session_id).unwrap();
        let record = &inner.sessions[index];
        assert_eq!(record.session.status, SessionStatus::Active);
        assert_eq!(
            record.engram.work_binding.as_ref(),
            Some(&self.binding_x),
            "active turn's work_binding must remain on opening item X"
        );
        assert_eq!(
            record.engram.named_root.as_ref(),
            Some(&self.root_x),
            "active turn's named_root must remain on opening item X"
        );
    }
}

#[test]
fn focused_owner_resolves_retained_bound_after_reclaim_and_restart_without_changing_active_turn() {
    let mut fixture = CrossItemPendingBound::setup("committed-replay", true);
    // Attach a real SQLite persistence worker so `queue_named_root_opening_continuation`
    // can persist and acknowledge the queued next-turn continuation durably.
    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.claimed.state.persist_tx = persist_tx;
    let persist_inner = fixture.claimed.state.inner.clone();
    let persist_path = fixture.claimed.state.persistence_path.clone();
    let persist_worker = std::thread::Builder::new()
        .name("termal-retained-bound-persist-test".to_owned())
        .spawn(move || {
            let mut cache = SqlitePersistConnectionCache::new();
            let mut fences = PersistFenceBatch::default();
            let mut watermark = 0;
            while let Ok(request) = persist_rx.recv() {
                let shutdown = matches!(fences.accept(request), PersistWorkerWaitOutcome::Shutdown);
                let (shutdown, _) = fences.drain_observed(&persist_rx, shutdown);
                if shutdown {
                    fences.fail(PersistFenceError::WorkerStopped);
                    break;
                }
                fences.mark_in_tick();
                let delta = collect_persist_delta_from_shared_state(&persist_inner, watermark);
                let mut timings = PersistTickTimings::default();
                if persist_delta_with_fences_timed(
                    &mut cache,
                    &persist_path,
                    &delta,
                    &mut fences,
                    &mut timings,
                )
                .is_ok()
                {
                    watermark = delta.watermark;
                }
            }
        })
        .expect("retained-bound test persist worker should spawn");
    let _persist_shutdown = {
        struct ShutdownGuard(
            std::sync::mpsc::Sender<PersistRequest>,
            Option<std::thread::JoinHandle<()>>,
        );
        impl Drop for ShutdownGuard {
            fn drop(&mut self) {
                let _ = self.0.send(PersistRequest::Shutdown);
                if let Some(handle) = self.1.take() {
                    let _ = handle.join();
                }
            }
        }
        ShutdownGuard(
            fixture.claimed.state.persist_tx.clone(),
            Some(persist_worker),
        )
    };

    // If the covering proof reports that the held claim's fence already advanced
    // past the held snapshot (recovered_fence -> recovered_fence + 1) while the
    // replay was in flight, refuse with a retryable conflict without installing
    // a stale selection or queueing a dead continuation.
    let advanced_fence = fixture.recovered_fence + 1;
    {
        let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_mut().unwrap();
        model
            .claim_fences
            .insert(fixture.original_event.root.claim_id.clone(), advanced_fence);
    }
    let advanced_err = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .unwrap_err();
    assert_eq!(advanced_err.status, StatusCode::CONFLICT);
    assert!(
        advanced_err
            .message
            .contains("fence advanced while settling its retained root binding"),
        "{advanced_err:?}"
    );
    fixture.assert_active_turn_still_on_x();
    {
        let inner = fixture.claimed.state.inner.lock().unwrap();
        assert!(
            inner.engram_work_source_roots.is_empty(),
            "stale fence from held snapshot must not be installed"
        );
        let index = inner
            .find_session_index(&fixture.claimed.session_id)
            .unwrap();
        assert!(
            inner.sessions[index].queued_prompts.is_empty(),
            "stale fence must not queue a continuation that dispatch will reject"
        );
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &fixture.original_event.root.store,
            &fixture.original_event.root.claim_id,
        )
        .expect("journal preserved");
        assert_eq!(
            journal.pending.as_ref(),
            Some(&fixture.original_event),
            "pending Bound remains intact for retry under the current fence"
        );
    }

    // Retry under the current advanced fence succeeds, installs the current
    // fence, queues the next-turn continuation, and preserves original event.
    fixture.recovered_fence = advanced_fence;
    let response = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .expect("focused current owner resolves retained Bound after reclaim and restart");

    assert_eq!(
        response.generation, fixture.original_event.root.generation,
        "resolution confirms the original generation rather than minting a new one"
    );
    let sends = fixture.bind_requests();
    assert_eq!(
        sends.len(),
        3,
        "initial send plus fence-advanced replay plus settled replay"
    );
    assert_eq!(
        sends[0], sends[1],
        "replay must reuse exact original intent, fence, generation, named_at and idempotency_key"
    );
    assert_eq!(sends[0], sends[2]);
    assert_eq!(sends[2], fixture.original_bind_request);
    assert_eq!(
        sends[2]["claim_fence"].as_i64(),
        Some(fixture.original_fence)
    );

    let seen_len = fixture
        .claimed
        .transport
        .named_roots
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .seen
        .len();
    assert_eq!(
        seen_len, 1,
        "one effective remote bind and no duplicate event"
    );

    fixture.assert_active_turn_still_on_x();

    let inner = fixture.claimed.state.inner.lock().unwrap();
    let journal = engram_root_journal(
        &inner.engram_named_root_journal,
        &fixture.original_event.root.store,
        &fixture.original_event.root.claim_id,
    )
    .expect("journal retained");
    assert!(journal.pending.is_none(), "pending intent settled");
    assert_eq!(
        journal.confirmed.as_ref().map(|(e, _)| e),
        Some(&fixture.original_event),
        "confirmed journal entry retains the original immutable fence and intent"
    );
    assert_eq!(
        journal.confirmed.as_ref().map(|(e, _)| e.root.claim_fence),
        Some(fixture.original_fence)
    );
    let expected_live_selection = EngramWorkSourceRoot {
        claim_fence: fixture.recovered_fence,
        ..fixture.original_event.root.clone()
    };
    assert!(
        inner
            .engram_work_source_roots
            .contains(&expected_live_selection),
        "local selection adopts the recovered live fence while preserving the original name identity"
    );
    assert!(
        response
            .notice
            .contains("TermAl queued a one-shot host continuation"),
        "recovered focused naming must queue the host-owned next-turn continuation: {:?}",
        response.notice
    );

    let index = inner
        .find_session_index(&fixture.claimed.session_id)
        .unwrap();
    let record = &inner.sessions[index];
    assert!(
        record.queued_prompts.iter().any(|queued| {
            record
                .engram
                .named_root_continuations
                .get(&queued.pending_prompt.id)
                .is_some_and(|cont| {
                    cont.work_ref == format!("w-{}", fixture.label_y)
                        && cont.claim_id == fixture.original_event.root.claim_id
                        && cont.claim_fence == fixture.recovered_fence
                        && cont.generation == fixture.original_event.root.generation
                })
        }),
        "queued continuation must target the focused claim's recovered fence and generation"
    );
    let staged = inner.sessions[index]
        .engram
        .pending_naming_selection
        .as_ref()
        .expect("next-turn selection staged for focused claim Y");
    assert_eq!(
        staged.binding.claim_id,
        fixture.original_event.root.claim_id
    );
    assert_eq!(staged.binding.claim_fence, fixture.recovered_fence);
    assert!(matches!(
        &staged.root,
        EngramNamedRootState::Bound { generation, .. }
            if *generation == fixture.original_event.root.generation as i64
    ));
}

#[test]
fn focused_owner_settles_uncommitted_retained_bound_after_reclaim_without_changing_active_turn() {
    let fixture = CrossItemPendingBound::setup("uncommitted-settle", false);
    let err = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(
        !err.message
            .contains("focus this claim and start a new turn"),
        "focused owner must not hit the unreachable focus-and-new-turn loop: {err:?}"
    );
    assert!(
        err.message.contains("named_root_binding_refused")
            && err.message.contains("name a root again"),
        "refusal must name the superseded fence and recovery step: {err:?}"
    );
    fixture.assert_active_turn_still_on_x();
    {
        let inner = fixture.claimed.state.inner.lock().unwrap();
        assert!(inner.engram_work_source_roots.is_empty());
        assert!(
            engram_root_journal(
                &inner.engram_named_root_journal,
                &fixture.original_event.root.store,
                &fixture.original_event.root.claim_id,
            )
            .is_none_or(|journal| journal.pending.is_none()),
            "stale uncommitted intent cleared or compacted"
        );
    }

    // Now naming Y under the recovered fence succeeds with a fresh generation,
    // still keeping the running turn on X.
    let named = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .expect("fresh naming succeeds after superseded pending intent settles");
    assert!(named.generation > fixture.original_event.root.generation);
    fixture.assert_active_turn_still_on_x();
}

#[test]
fn focused_owner_retires_stale_replayed_bound_when_canonical_state_moved_without_clobbering_active_turn()
 {
    let fixture = CrossItemPendingBound::setup("canonical-moved", true);
    // Script the canonical reads so that:
    // 1. Pre-replay authoritative_read returns `none` (entering the replay-readback branch).
    // 2. Covering read inside send_engram_root_event confirms `bound` matching original_event.
    // 3. Post-replay status read returns `unbound_by_release`, exercising
    //    `retire_engram_root_replay_checked`'s cross-item guard directly.
    {
        let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_mut().unwrap();
        let claim_id = fixture.original_event.root.claim_id.clone();
        let binding = model.read_bindings[&claim_id].clone();
        let latest = model.latest[&claim_id].clone();
        let project_id = model
            .project_id
            .clone()
            .unwrap_or_else(|| "github.com/example/source-root".to_owned());
        let run_gen = model.run_generations[&binding.run_id];
        let latest_event = json!({
            "event": latest["event"],
            "position": latest["position"],
            "kind": latest["kind"],
            "generation": latest["generation"],
            "workspace_id": latest["workspace_id"],
            "named_at": latest["named_at"],
        });
        let make_read = |named_root: Value, cut: i64, run_state: &str, event: Value| {
            json!({
                "project_id": project_id,
                "work_id": binding.work_id,
                "root_execution_id": binding.root_execution_id,
                "run_id": binding.run_id,
                "claim_id": binding.claim_id,
                "run": {"state": run_state, "generation": run_gen},
                "claim": {"state": "active", "fence": fixture.recovered_fence},
                "named_root": named_root,
                "latest_event": event,
                "read_cut": {"feed": {"kind": "run_execution", "id": binding.run_id}, "position": cut},
            })
        };
        let bound_root = json!({
            "state": "bound",
            "workspace_id": latest["workspace_id"],
            "generation": latest["generation"],
            "named_at": latest["named_at"],
        });
        let released_root = json!({
            "state": "unbound_by_release",
            "last_generation": fixture.original_event.root.generation as i64,
            "released_at_position": 100,
        });
        let pos = latest["position"]["position"].as_i64().unwrap();
        model.scripted_root_reads.insert(
            claim_id.clone(),
            std::collections::VecDeque::from([
                make_read(json!({"state": "none"}), 1, "claimed", Value::Null),
                make_read(bound_root, pos.max(1), "claimed", latest_event.clone()),
                make_read(released_root, 100, "open", latest_event),
            ]),
        );
        // After the 3 scripted reads, leave Engram in the released state for the
        // subsequent fresh-naming check.
        model
            .released
            .insert(claim_id, fixture.original_event.root.generation as i64);
    }
    let err = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(
        err.message
            .contains("the replayed event is no longer an active named root; name the worktree again to create a fresh generation"),
        "expected retire_engram_root_replay_checked conflict: {err:?}"
    );
    fixture.assert_active_turn_still_on_x();
    {
        let inner = fixture.claimed.state.inner.lock().unwrap();
        assert!(
            inner.engram_work_source_roots.is_empty(),
            "stale canonical state must not install a local selection"
        );
        assert!(
            engram_root_journal(
                &inner.engram_named_root_journal,
                &fixture.original_event.root.store,
                &fixture.original_event.root.claim_id,
            )
            .is_none_or(|journal| journal.pending.is_none() && journal.obsolete),
            "stale replayed journal retired or compacted"
        );
    }
    // Subsequent naming under the recovered fence now succeeds with a fresh generation.
    let named = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .expect("fresh naming succeeds after retiring stale replay");
    assert!(named.generation > fixture.original_event.root.generation);
    fixture.assert_active_turn_still_on_x();
}

#[test]
fn focused_owner_refuses_stale_selection_when_post_replay_read_shows_advanced_fence() {
    let fixture = CrossItemPendingBound::setup("post-replay-fence-advance", true);
    let advanced_fence = fixture.recovered_fence + 1;
    // Script the canonical reads so that:
    // 1. Pre-replay authoritative_read returns `none` at recovered_fence F.
    // 2. Covering proof inside send_engram_root_event returns `bound` at F.
    // 3. Post-replay lifecycle read returns the same `bound`, but claim.fence
    //    has advanced to F + 1. The host must refuse with a retryable conflict,
    //    preserve journal.pending, install no selection at F, and queue no
    //    continuation that live focus validation would drop at F + 1.
    {
        let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_mut().unwrap();
        let claim_id = fixture.original_event.root.claim_id.clone();
        let binding = model.read_bindings[&claim_id].clone();
        let latest = model.latest[&claim_id].clone();
        let project_id = model
            .project_id
            .clone()
            .unwrap_or_else(|| "github.com/example/source-root".to_owned());
        let run_gen = model.run_generations[&binding.run_id];
        let latest_event = json!({
            "event": latest["event"],
            "position": latest["position"],
            "kind": latest["kind"],
            "generation": latest["generation"],
            "workspace_id": latest["workspace_id"],
            "named_at": latest["named_at"],
        });
        let make_read = |named_root: Value, cut: i64, fence: i64, event: Value| {
            json!({
                "project_id": project_id,
                "work_id": binding.work_id,
                "root_execution_id": binding.root_execution_id,
                "run_id": binding.run_id,
                "claim_id": binding.claim_id,
                "run": {"state": "claimed", "generation": run_gen},
                "claim": {"state": "active", "fence": fence},
                "named_root": named_root,
                "latest_event": event,
                "read_cut": {"feed": {"kind": "run_execution", "id": binding.run_id}, "position": cut},
            })
        };
        let bound_root = json!({
            "state": "bound",
            "workspace_id": latest["workspace_id"],
            "generation": latest["generation"],
            "named_at": latest["named_at"],
        });
        let pos = latest["position"]["position"].as_i64().unwrap();
        model.scripted_root_reads.insert(
            claim_id.clone(),
            std::collections::VecDeque::from([
                make_read(
                    json!({"state": "none"}),
                    1,
                    fixture.recovered_fence,
                    Value::Null,
                ),
                make_read(
                    bound_root.clone(),
                    pos.max(1),
                    fixture.recovered_fence,
                    latest_event.clone(),
                ),
                make_read(bound_root, pos.max(1), advanced_fence, latest_event),
            ]),
        );
        // After the 3 scripted reads, leave Engram at the advanced fence F + 1
        // so the subsequent retry under F + 1 settles cleanly.
        model.claim_fences.insert(claim_id, advanced_fence);
    }

    let err = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(
        err.message
            .contains("the held claim's fence advanced while settling its retained root binding"),
        "post-replay fence advance must return retryable conflict: {err:?}"
    );
    fixture.assert_active_turn_still_on_x();
    {
        let inner = fixture.claimed.state.inner.lock().unwrap();
        assert!(
            inner.engram_work_source_roots.is_empty(),
            "post-replay fence advance must not install a stale selection at fence F"
        );
        let index = inner
            .find_session_index(&fixture.claimed.session_id)
            .unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .pending_naming_selection
                .is_none(),
            "post-replay fence advance must not stage a stale selection"
        );
        assert!(
            inner.sessions[index]
                .engram
                .named_root_continuations
                .is_empty(),
            "post-replay fence advance must not queue a dead continuation"
        );
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &fixture.original_event.root.store,
            &fixture.original_event.root.claim_id,
        )
        .expect("journal preserved");
        assert_eq!(
            journal.pending.as_ref(),
            Some(&fixture.original_event),
            "pending Bound must stay preserved for retry under fence F + 1"
        );
    }

    // Retrying under the advanced fence F + 1 now settles cleanly and adopts F + 1.
    let mut advanced_held = fixture.held_claims(true, false);
    advanced_held.items[0].claim_fence = advanced_fence;
    advanced_held.items[0]
        .control_binding
        .as_mut()
        .unwrap()
        .claim_fence = advanced_fence;
    let resolved = fixture
        .retry_naming_with(vec![advanced_held])
        .expect("retry under advanced fence settles retained Bound");
    assert_eq!(resolved.generation, fixture.original_event.root.generation);
    fixture.assert_active_turn_still_on_x();
    let inner = fixture.claimed.state.inner.lock().unwrap();
    let entry = engram_work_source_root_for_work(
        &inner.engram_work_source_roots,
        &fixture.original_event.root.store,
        &fixture.original_event.root.work_id,
    )
    .expect("selection installed under advanced fence");
    assert_eq!(entry.claim_fence, advanced_fence);
    assert_eq!(entry.generation, fixture.original_event.root.generation);
}

#[test]
fn focused_owner_refuses_retained_bound_when_claim_lapses_at_same_fence_and_retires_on_closure() {
    // Helper to build canonical named_root_read JSON payloads with explicit
    // run/claim lifecycle fields at the fixture's recovered fence.
    let script_reads = |fixture: &CrossItemPendingBound, reads: Vec<Value>| {
        let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_mut().unwrap();
        model.scripted_root_reads.insert(
            fixture.original_event.root.claim_id.clone(),
            std::collections::VecDeque::from(reads),
        );
    };
    let make_bound_read = |fixture: &CrossItemPendingBound,
                           named_root_none: bool,
                           run_state: &str,
                           claim_value: Value|
     -> Value {
        let guard = fixture.claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_ref().unwrap();
        let claim_id = &fixture.original_event.root.claim_id;
        let binding = &model.read_bindings[claim_id];
        let latest = &model.latest[claim_id];
        let project_id = model
            .project_id
            .as_deref()
            .unwrap_or("github.com/example/source-root");
        let run_gen = model.run_generations[&binding.run_id];
        let pos = latest["position"]["position"].as_i64().unwrap().max(1);
        let (named_root, latest_event, cut) = if named_root_none {
            (json!({"state": "none"}), Value::Null, 1)
        } else {
            (
                json!({
                    "state": "bound",
                    "workspace_id": latest["workspace_id"],
                    "generation": latest["generation"],
                    "named_at": latest["named_at"],
                }),
                json!({
                    "event": latest["event"],
                    "position": latest["position"],
                    "kind": latest["kind"],
                    "generation": latest["generation"],
                    "workspace_id": latest["workspace_id"],
                    "named_at": latest["named_at"],
                }),
                pos,
            )
        };
        json!({
            "project_id": project_id,
            "work_id": binding.work_id,
            "root_execution_id": binding.root_execution_id,
            "run_id": binding.run_id,
            "claim_id": binding.claim_id,
            "run": {"state": run_state, "generation": run_gen},
            "claim": claim_value,
            "named_root": named_root,
            "latest_event": latest_event,
            "read_cut": {"feed": {"kind": "run_execution", "id": binding.run_id}, "position": cut},
        })
    };

    // Case 1: Same-fence claim lapse observed on the covering proof (`reply.proof`)
    // when pre-replay authoritative_read already saw Bound (skipping post_replay_read).
    {
        let fixture = CrossItemPendingBound::setup("same-fence-lapse-reply", true);
        let active_claim = json!({
            "state": "active",
            "holder": fixture.claimed.session_id,
            "fence": fixture.recovered_fence,
            "expires_at": "2099-01-01T00:00:00.000Z",
        });
        let lapsed_claim = json!({
            "state": "active",
            "holder": fixture.claimed.session_id,
            "fence": fixture.recovered_fence,
            "expires_at": "2020-01-01T00:00:00.000Z",
        });
        let reads = vec![
            make_bound_read(&fixture, false, "claimed", active_claim.clone()),
            make_bound_read(&fixture, false, "claimed", lapsed_claim),
        ];
        script_reads(&fixture, reads);

        let err = fixture
            .retry_naming_with(vec![fixture.held_claims(true, false)])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message.contains("no longer confirmed active"),
            "same-fence lapse must refuse publication: {err:?}"
        );
        fixture.assert_active_turn_still_on_x();
        {
            let inner = fixture.claimed.state.inner.lock().unwrap();
            assert!(inner.engram_work_source_roots.is_empty());
            let index = inner
                .find_session_index(&fixture.claimed.session_id)
                .unwrap();
            assert!(
                inner.sessions[index]
                    .engram
                    .pending_naming_selection
                    .is_none()
            );
            assert!(
                inner.sessions[index]
                    .engram
                    .named_root_continuations
                    .is_empty()
            );
            let journal = engram_root_journal(
                &inner.engram_named_root_journal,
                &fixture.original_event.root.store,
                &fixture.original_event.root.claim_id,
            )
            .expect("journal retained on unconfirmed lapse");
            assert_eq!(
                journal.pending.as_ref(),
                Some(&fixture.original_event),
                "unconfirmed same-fence lapse must retain pending recovery custody"
            );
            assert!(!journal.obsolete);
        }

        // Retrying once Engram reports an active non-expired lease settles cleanly.
        let resolved = fixture
            .retry_naming_with(vec![fixture.held_claims(true, false)])
            .expect("retry settles once claim lease is active");
        assert_eq!(resolved.generation, fixture.original_event.root.generation);
        fixture.assert_active_turn_still_on_x();
    }

    // Case 2: Same-fence claim lapse observed on `post_replay_read` when
    // pre-replay authoritative_read returned `none`.
    {
        let fixture = CrossItemPendingBound::setup("same-fence-lapse-post", true);
        let active_claim = json!({
            "state": "active",
            "holder": fixture.claimed.session_id,
            "fence": fixture.recovered_fence,
            "expires_at": "2099-01-01T00:00:00.000Z",
        });
        let lapsed_claim = json!({
            "state": "active",
            "holder": fixture.claimed.session_id,
            "fence": fixture.recovered_fence,
            "expires_at": "2020-01-01T00:00:00.000Z",
        });
        let reads = vec![
            make_bound_read(&fixture, true, "claimed", active_claim.clone()),
            make_bound_read(&fixture, false, "claimed", active_claim),
            make_bound_read(&fixture, false, "claimed", lapsed_claim),
        ];
        script_reads(&fixture, reads);

        let err = fixture
            .retry_naming_with(vec![fixture.held_claims(true, false)])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message.contains("no longer confirmed active"),
            "post_replay_read same-fence lapse must refuse publication: {err:?}"
        );
        fixture.assert_active_turn_still_on_x();
        let inner = fixture.claimed.state.inner.lock().unwrap();
        assert!(inner.engram_work_source_roots.is_empty());
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &fixture.original_event.root.store,
            &fixture.original_event.root.claim_id,
        )
        .expect("journal preserved");
        assert_eq!(journal.pending.as_ref(), Some(&fixture.original_event));
        assert!(!journal.obsolete);
    }

    // Case 3: Definitive claim closure (`claim.state == "released"`) at the same
    // fence while canonical `named_root` remains `Bound` (matching reclamation.rs):
    // must refuse installation and retire the journal via canonical retirement.
    {
        let fixture = CrossItemPendingBound::setup("same-fence-released", true);
        let active_claim = json!({
            "state": "active",
            "holder": fixture.claimed.session_id,
            "fence": fixture.recovered_fence,
            "expires_at": "2099-01-01T00:00:00.000Z",
        });
        let released_claim = json!({
            "state": "released",
            "holder": fixture.claimed.session_id,
            "fence": fixture.recovered_fence,
        });
        let reads = vec![
            make_bound_read(&fixture, false, "claimed", active_claim),
            make_bound_read(&fixture, false, "open", released_claim.clone()),
            make_bound_read(&fixture, false, "open", released_claim),
        ];
        script_reads(&fixture, reads);

        let err = fixture
            .retry_naming_with(vec![fixture.held_claims(true, false)])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message.contains("claim or run is no longer active"),
            "definitive closure must refuse and retire: {err:?}"
        );
        fixture.assert_active_turn_still_on_x();
        let inner = fixture.claimed.state.inner.lock().unwrap();
        assert!(inner.engram_work_source_roots.is_empty());
        let index = inner
            .find_session_index(&fixture.claimed.session_id)
            .unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .pending_naming_selection
                .is_none()
        );
        assert!(
            inner.sessions[index]
                .engram
                .named_root_continuations
                .is_empty()
        );
        assert!(
            engram_root_journal(
                &inner.engram_named_root_journal,
                &fixture.original_event.root.store,
                &fixture.original_event.root.claim_id,
            )
            .is_none_or(|journal| journal.pending.is_none() && journal.obsolete),
            "definitive closure must canonically retire or compact the replayed journal"
        );
    }
}

#[test]
fn focused_owner_reconciles_orphaned_retained_bound_via_authoritative_read_without_changing_active_turn()
 {
    let mut fixture = CrossItemPendingBound::setup("orphaned-read", false);
    // Unbind the original reporting session's project so its reporter identity
    // is unavailable while the successor session holds and focuses claim Y and
    // keeps an active turn on X.
    replace_or_unbind_naming_session(&mut fixture.claimed, &fixture.label_y, false);
    {
        let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_mut().unwrap();
        model.claim_fences.insert(
            fixture.original_event.root.claim_id.clone(),
            fixture.recovered_fence,
        );
    }
    fixture.claimed.record_mut(|record| {
        record.session.status = SessionStatus::Active;
        record.engram.work_binding = Some(fixture.binding_x.clone());
        record.engram.named_root = Some(fixture.root_x.clone());
    });
    let binds_before = fixture.bind_requests().len();
    // If focus moves from Y to X between the first held-claims read and the
    // second recheck inside bind_fresh_engram_source_root_for_naming_until,
    // cross-item orphan reconciliation must refuse rather than authorize from
    // the stale first snapshot.
    let stale_focus_err = fixture
        .retry_naming_with(vec![
            fixture.held_claims(true, false),
            fixture.held_claims(false, true),
        ])
        .unwrap_err();
    assert_eq!(stale_focus_err.status, StatusCode::CONFLICT);
    assert!(
        stale_focus_err.message.contains(
            "focus this claim and start a turn before recovering its orphaned source-root intent"
        ),
        "{stale_focus_err:?}"
    );
    assert_eq!(fixture.bind_requests().len(), binds_before);
    fixture.assert_active_turn_still_on_x();

    // Missing retained read_binding must refuse without mutating the journal or sending a bind.
    {
        let saved_read_binding = {
            let mut inner = fixture.claimed.state.inner.lock().unwrap();
            inner.engram_named_root_journal[0].read_binding.take()
        };
        let missing_rb_err = fixture
            .retry_naming_with(vec![fixture.held_claims(true, false)])
            .unwrap_err();
        assert_eq!(missing_rb_err.status, StatusCode::CONFLICT);
        assert!(
            missing_rb_err
                .message
                .contains("no exact canonical run association"),
            "{missing_rb_err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();
        {
            let mut inner = fixture.claimed.state.inner.lock().unwrap();
            let journal = &mut inner.engram_named_root_journal[0];
            assert_eq!(
                journal.pending.as_ref(),
                Some(&fixture.original_event),
                "missing read_binding must leave orphaned pending Bound untouched"
            );
            assert!(journal.reconciliation.is_none());
            journal.read_binding = saved_read_binding;
        }
    }

    // Unsettled orphan readback: canonical `none` at the original fence does
    // not prove whether the lost bind failed or is still pending, so the host
    // must NOT tell the caller to name a fresh generation while pending stays.
    {
        {
            let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
            let model = guard.as_mut().unwrap();
            model.claim_fences.insert(
                fixture.original_event.root.claim_id.clone(),
                fixture.original_fence,
            );
        }
        let mut orig_fence_held = fixture.held_claims(true, false);
        orig_fence_held.items[0].claim_fence = fixture.original_fence;
        orig_fence_held.items[0]
            .control_binding
            .as_mut()
            .unwrap()
            .claim_fence = fixture.original_fence;
        let unsettled_err = fixture
            .retry_naming_with(vec![orig_fence_held])
            .unwrap_err();
        assert_eq!(unsettled_err.status, StatusCode::CONFLICT);
        assert!(
            unsettled_err
                .message
                .contains("did not settle pending binding")
                && unsettled_err.message.contains(&format!(
                    "generation {}",
                    fixture.original_event.root.generation
                )),
            "unsettled orphan refusal must identify the pending event and missing proof: {unsettled_err:?}"
        );
        assert!(
            !unsettled_err
                .message
                .contains("Retry naming a valid worktree for a fresh generation"),
            "unsettled orphan must not advise naming a fresh generation: {unsettled_err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();
        {
            let inner = fixture.claimed.state.inner.lock().unwrap();
            let journal = engram_root_journal(
                &inner.engram_named_root_journal,
                &fixture.original_event.root.store,
                &fixture.original_event.root.claim_id,
            )
            .expect("journal retained");
            assert_eq!(
                journal.pending.as_ref(),
                Some(&fixture.original_event),
                "unsettled readback keeps pending Bound intact"
            );
            assert!(
                journal
                    .reconciliation
                    .as_ref()
                    .is_some_and(|read| !read.settled)
            );
        }
        // Restore recovered fence so the next read supersedes and settles the orphan.
        let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_mut().unwrap();
        model.claim_fences.insert(
            fixture.original_event.root.claim_id.clone(),
            fixture.recovered_fence,
        );
    }

    let err = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(
        err.message.contains(
            "the original reporter is unavailable; authoritative recovery settled its pending intent"
        ),
        "{err:?}"
    );
    assert_eq!(
        fixture.bind_requests().len(),
        binds_before,
        "orphaned recovery must use authoritative readback without sending a bind"
    );
    fixture.assert_active_turn_still_on_x();
    {
        let inner = fixture.claimed.state.inner.lock().unwrap();
        assert!(
            engram_root_journal(
                &inner.engram_named_root_journal,
                &fixture.original_event.root.store,
                &fixture.original_event.root.claim_id,
            )
            .is_none_or(|journal| {
                journal.pending.is_none()
                    && journal
                        .reconciliation
                        .as_ref()
                        .is_some_and(|read| read.settled)
            }),
            "authoritative read settles and retires or compacts the orphaned intent"
        );
    }
    // Subsequent naming under the recovered fence succeeds with a fresh generation
    // while keeping the running turn on X.
    let named = fixture
        .retry_naming_with(vec![fixture.held_claims(true, false)])
        .expect("fresh naming succeeds after orphaned authoritative reconciliation");
    assert!(named.generation > fixture.original_event.root.generation);
    fixture.assert_active_turn_still_on_x();

    // Cross-item orphan reconciliation must also refuse without mutating the
    // journal when the held snapshot names a different canonical run.
    {
        let mut alt_fixture = CrossItemPendingBound::setup("orphaned-wrong-run", false);
        replace_or_unbind_naming_session(&mut alt_fixture.claimed, &alt_fixture.label_y, false);
        {
            let mut guard = alt_fixture.claimed.transport.named_roots.lock().unwrap();
            let model = guard.as_mut().unwrap();
            model.claim_fences.insert(
                alt_fixture.original_event.root.claim_id.clone(),
                alt_fixture.recovered_fence,
            );
        }
        alt_fixture.claimed.record_mut(|record| {
            record.session.status = SessionStatus::Active;
            record.engram.work_binding = Some(alt_fixture.binding_x.clone());
            record.engram.named_root = Some(alt_fixture.root_x.clone());
        });
        let alt_binds_before = alt_fixture.bind_requests().len();
        let mut alt_held = alt_fixture.held_claims(true, false);
        let alt_binding = alt_held.items[0].control_binding.as_mut().unwrap();
        alt_binding.root_execution_id = format!("{}-replacement", alt_binding.root_execution_id);
        {
            let mut guard = alt_fixture.claimed.transport.named_roots.lock().unwrap();
            let model = guard.as_mut().unwrap();
            model
                .read_bindings
                .insert(alt_binding.claim_id.clone(), alt_binding.clone());
        }
        let wrong_run_err = alt_fixture.retry_naming_with(vec![alt_held]).unwrap_err();
        assert_eq!(wrong_run_err.status, StatusCode::CONFLICT);
        assert!(
            wrong_run_err.message.contains(
                "orphaned source-root intent belongs to a different canonical run association"
            ),
            "{wrong_run_err:?}"
        );
        assert_eq!(alt_fixture.bind_requests().len(), alt_binds_before);
        alt_fixture.assert_active_turn_still_on_x();
        let inner = alt_fixture.claimed.state.inner.lock().unwrap();
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &alt_fixture.original_event.root.store,
            &alt_fixture.original_event.root.claim_id,
        )
        .expect("journal preserved");
        assert_eq!(
            journal.pending.as_ref(),
            Some(&alt_fixture.original_event),
            "mismatched canonical run must leave orphaned pending Bound untouched"
        );
        assert!(journal.reconciliation.is_none());
    }
}

#[test]
fn focused_owner_preserves_orphaned_ended_custody_when_active_turn_is_on_another_item() {
    let label_y = "rb-orphaned-ended";
    let mut claimed = EOCheckedTurn::idle(label_y, true);
    let worktree_y = naming_worktree(&claimed.root);
    let bound = request_naming(
        &claimed,
        label_y,
        Some(&worktree_y),
        vec![naming_claim(label_y)],
    )
    .expect("initial bind installs Y selection");

    // Refuse the explicit clear in Engram so canonical state stays Bound at
    // `bound.generation` while TermAl retains a pending Ended intent and keeps
    // Y's local selection installed.
    {
        let mut guard = claimed.transport.named_roots.lock().unwrap();
        guard.as_mut().unwrap().refuse_next = true;
    }
    let clear_err =
        request_naming(&claimed, label_y, None, vec![naming_claim(label_y)]).unwrap_err();
    assert!(
        clear_err.message.contains("named_root_binding_refused"),
        "{clear_err:?}"
    );

    let (installed_y, ended_event) = {
        let inner = claimed.state.inner.lock().unwrap();
        let installed = inner
            .engram_work_source_roots
            .iter()
            .find(|root| root.generation == bound.generation)
            .cloned()
            .expect("refused clear retains local selection");
        let pending = engram_root_journal(
            &inner.engram_named_root_journal,
            &installed.store,
            &installed.claim_id,
        )
        .and_then(|journal| journal.pending.clone())
        .expect("refused clear retains pending Ended intent");
        assert_eq!(pending.kind, EngramNamedRootKind::Ended);
        (installed, pending)
    };

    // Unbind the original reporting session so the pending Ended becomes
    // orphaned, then place the successor session in an active turn bound to X
    // while Y is uniquely focused in Engram.
    replace_or_unbind_naming_session(&mut claimed, label_y, false);
    let binding_x = test_control_work_binding("eo-check-prev-orphaned-ended", 1);
    let root_x = EngramNamedRootState::Bound {
        workspace_id: "\\\\?\\C:\\previous\\item-x-ended".to_owned(),
        generation: 1,
        named_at: "2026-12-14T00:00:00.000Z".to_owned(),
    };
    claimed.record_mut(|record| {
        record.session.status = SessionStatus::Active;
        record.active_turn_generation = record.active_turn_generation.saturating_add(1);
        record.engram.work_binding = Some(binding_x.clone());
        record.engram.named_root = Some(root_x.clone());
    });

    let held_y_focused = EngramHeldClaims {
        items: vec![
            naming_claim(label_y).items.pop().unwrap(),
            EngramHeldClaim {
                work_id: binding_x.work_id.clone(),
                short_ref: "w-prev-orphaned-ended".to_owned(),
                claim_id: binding_x.claim_id.clone(),
                claim_fence: binding_x.claim_fence,
                focused: false,
                control_binding: Some(binding_x.clone()),
            },
        ],
        omitted: 0,
    };

    let bind_requests_before = claimed
        .transport
        .requests()
        .into_iter()
        .filter(|r| r.request["operation"] == "named_root_bind")
        .count();

    for path in [None, Some(worktree_y.as_path())] {
        let err =
            request_naming(&claimed, label_y, path, vec![held_y_focused.clone()]).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT, "path={path:?}: {err:?}");
        assert!(
            err.message.contains(
                "focus this claim and start a turn before recovering its orphaned source-root intent"
            ),
            "orphaned Ended must keep same-session custody guard (path={path:?}): {err:?}"
        );
    }

    let bind_requests_after = claimed
        .transport
        .requests()
        .into_iter()
        .filter(|r| r.request["operation"] == "named_root_bind")
        .count();
    assert_eq!(
        bind_requests_after, bind_requests_before,
        "refused orphaned Ended recovery must not send a transport event"
    );

    let inner = claimed.state.inner.lock().unwrap();
    assert_eq!(
        engram_work_source_root_for_claim(
            &inner.engram_work_source_roots,
            &installed_y.store,
            &installed_y.work_id,
            &installed_y.claim_id,
        ),
        Some(&installed_y),
        "orphaned Ended refusal must preserve Y's local selection when canonical state is still Bound"
    );
    let journal = engram_root_journal(
        &inner.engram_named_root_journal,
        &installed_y.store,
        &installed_y.claim_id,
    )
    .expect("journal retained");
    assert_eq!(
        journal.pending.as_ref(),
        Some(&ended_event),
        "orphaned Ended pending intent must stay intact"
    );
    assert!(!journal.obsolete, "journal must not be retired");
    assert!(
        journal.reconciliation.is_none(),
        "cross-item refusal must not record a reconciliation that retires local selection"
    );
    let index = inner.find_session_index(&claimed.session_id).unwrap();
    assert_eq!(
        inner.sessions[index].engram.work_binding.as_ref(),
        Some(&binding_x),
        "active turn's work_binding must stay on X"
    );
    assert_eq!(
        inner.sessions[index].engram.named_root.as_ref(),
        Some(&root_x),
        "active turn's named_root must stay on X"
    );
}

#[test]
fn focused_owner_preserves_prior_selection_on_unsettled_cross_item_orphaned_bound_rename() {
    let label_y = "rb-orphaned-rename";
    let mut claimed = EOCheckedTurn::idle(label_y, true);
    let worktree_y1 = naming_worktree(&claimed.root);
    let worktree_y2 = claimed.root.join(".worktrees").join("naming-2");
    run_git_test_command(
        &claimed.root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "naming-2",
            worktree_y2.to_str().unwrap(),
        ],
    );

    // Install gen 1 cleanly on Y, then fail a rename to worktree_y2 so gen 1
    // remains both locally installed and canonically Bound while gen 2 stays
    // pending in the journal.
    let gen1 = request_naming(
        &claimed,
        label_y,
        Some(&worktree_y1),
        vec![naming_claim(label_y)],
    )
    .expect("initial gen 1 bind succeeds");
    {
        let mut guard = claimed.transport.named_roots.lock().unwrap();
        let model = guard.as_mut().unwrap();
        let initial_binding = naming_claim(label_y).items[0]
            .control_binding
            .clone()
            .unwrap();
        model
            .claim_fences
            .insert(initial_binding.claim_id, initial_binding.claim_fence);
        model.refuse_next = true;
    }
    let rename_err = request_naming(
        &claimed,
        label_y,
        Some(&worktree_y2),
        vec![naming_claim(label_y)],
    )
    .unwrap_err();
    assert!(
        rename_err.message.contains("named_root_binding_refused"),
        "{rename_err:?}"
    );

    let (installed_gen1, pending_gen2) = {
        let inner = claimed.state.inner.lock().unwrap();
        let installed = inner
            .engram_work_source_roots
            .iter()
            .find(|root| root.generation == gen1.generation)
            .cloned()
            .expect("gen 1 selection remains installed");
        let pending = engram_root_journal(
            &inner.engram_named_root_journal,
            &installed.store,
            &installed.claim_id,
        )
        .and_then(|journal| journal.pending.clone())
        .expect("failed rename retains pending Bound gen 2");
        assert_eq!(pending.kind, EngramNamedRootKind::Bound);
        assert!(pending.root.generation > gen1.generation);
        (installed, pending)
    };

    // Orphan the original reporter and put the successor in an active turn on X
    // while Y is uniquely focused at the unchanged fence (so canonical state
    // Bound gen 1 does not settle pending gen 2).
    replace_or_unbind_naming_session(&mut claimed, label_y, false);
    let binding_x = test_control_work_binding("eo-check-prev-orphaned-rename", 1);
    let root_x = EngramNamedRootState::Bound {
        workspace_id: "\\\\?\\C:\\previous\\item-x-rename".to_owned(),
        generation: 1,
        named_at: "2026-12-14T00:00:00.000Z".to_owned(),
    };
    claimed.record_mut(|record| {
        record.session.status = SessionStatus::Active;
        record.active_turn_generation = record.active_turn_generation.saturating_add(1);
        record.engram.work_binding = Some(binding_x.clone());
        record.engram.named_root = Some(root_x.clone());
    });
    let held_y_focused = EngramHeldClaims {
        items: vec![
            naming_claim(label_y).items.pop().unwrap(),
            EngramHeldClaim {
                work_id: binding_x.work_id.clone(),
                short_ref: "w-prev-orphaned-rename".to_owned(),
                claim_id: binding_x.claim_id.clone(),
                claim_fence: binding_x.claim_fence,
                focused: false,
                control_binding: Some(binding_x.clone()),
            },
        ],
        omitted: 0,
    };

    let err =
        request_naming(&claimed, label_y, Some(&worktree_y2), vec![held_y_focused]).unwrap_err();
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(
        err.message.contains("did not settle pending binding"),
        "unsettled cross-item orphan rename must report unsettled readback: {err:?}"
    );

    let inner = claimed.state.inner.lock().unwrap();
    assert_eq!(
        engram_work_source_root_for_claim(
            &inner.engram_work_source_roots,
            &installed_gen1.store,
            &installed_gen1.work_id,
            &installed_gen1.claim_id,
        ),
        Some(&installed_gen1),
        "unsettled cross-item orphan readback must not drop Y's still-canonical gen 1 selection"
    );
    let journal = engram_root_journal(
        &inner.engram_named_root_journal,
        &installed_gen1.store,
        &installed_gen1.claim_id,
    )
    .expect("journal preserved");
    assert_eq!(journal.pending.as_ref(), Some(&pending_gen2));
    assert!(
        !journal.obsolete,
        "unsettled cross-item orphan must not retire journal"
    );
    assert!(
        journal
            .reconciliation
            .as_ref()
            .is_some_and(|read| read.intent == pending_gen2 && !read.settled)
    );
    let index = inner.find_session_index(&claimed.session_id).unwrap();
    assert_eq!(
        inner.sessions[index].engram.work_binding.as_ref(),
        Some(&binding_x)
    );
    assert_eq!(
        inner.sessions[index].engram.named_root.as_ref(),
        Some(&root_x)
    );
    drop(inner);

    // Part 2: Advancing the claim fence settles the orphaned failed rename
    // while Engram still reports gen 1 as Bound. Cross-item reconciliation must
    // clear only the superseded pending rename, preserve gen 1's confirmation
    // and local selection, and allow naming worktree_y1 to take the kept-name
    // path without allocating a new generation.
    let advanced_fence = installed_gen1.claim_fence + 4;
    {
        let mut guard = claimed.transport.named_roots.lock().unwrap();
        guard
            .as_mut()
            .unwrap()
            .claim_fences
            .insert(installed_gen1.claim_id.clone(), advanced_fence);
    }
    let mut held_y_advanced = EngramHeldClaims {
        items: vec![
            naming_claim(label_y).items.pop().unwrap(),
            EngramHeldClaim {
                work_id: binding_x.work_id.clone(),
                short_ref: "w-prev-orphaned-rename".to_owned(),
                claim_id: binding_x.claim_id.clone(),
                claim_fence: binding_x.claim_fence,
                focused: false,
                control_binding: Some(binding_x.clone()),
            },
        ],
        omitted: 0,
    };
    held_y_advanced.items[0].claim_fence = advanced_fence;
    held_y_advanced.items[0]
        .control_binding
        .as_mut()
        .unwrap()
        .claim_fence = advanced_fence;

    let settled_err = request_naming(
        &claimed,
        label_y,
        Some(&worktree_y2),
        vec![held_y_advanced.clone()],
    )
    .unwrap_err();
    assert_eq!(settled_err.status, StatusCode::CONFLICT);
    assert!(
        settled_err
            .message
            .contains("authoritative recovery settled its pending intent"),
        "{settled_err:?}"
    );
    {
        let inner = claimed.state.inner.lock().unwrap();
        assert_eq!(
            engram_work_source_root_for_claim(
                &inner.engram_work_source_roots,
                &installed_gen1.store,
                &installed_gen1.work_id,
                &installed_gen1.claim_id,
            ),
            Some(&installed_gen1),
            "settled orphaned rename must preserve Y's still-canonical gen 1 selection"
        );
        let journal = engram_root_journal(
            &inner.engram_named_root_journal,
            &installed_gen1.store,
            &installed_gen1.claim_id,
        )
        .expect("journal retained");
        assert!(
            journal.pending.is_none(),
            "superseded pending rename cleared"
        );
        assert!(
            !journal.obsolete,
            "still-canonical confirmed gen 1 journal must not be retired"
        );
        assert!(
            journal
                .confirmed
                .as_ref()
                .is_some_and(|(event, _)| event.root.generation == gen1.generation),
            "prior confirmed gen 1 entry must remain intact"
        );
        let index = inner.find_session_index(&claimed.session_id).unwrap();
        assert_eq!(
            inner.sessions[index].engram.work_binding.as_ref(),
            Some(&binding_x)
        );
        assert_eq!(
            inner.sessions[index].engram.named_root.as_ref(),
            Some(&root_x)
        );
    }

    let binds_before_kept = claimed
        .transport
        .requests()
        .into_iter()
        .filter(|r| r.request["operation"] == "named_root_bind")
        .count();
    let kept = request_naming(
        &claimed,
        label_y,
        Some(&worktree_y1),
        vec![held_y_advanced.clone()],
    )
    .expect("naming prior worktree_y1 keeps confirmed gen 1");
    assert_eq!(
        kept.generation, gen1.generation,
        "kept-name path must reuse confirmed gen 1 rather than allocating a new generation"
    );
    let binds_after_kept = claimed
        .transport
        .requests()
        .into_iter()
        .filter(|r| r.request["operation"] == "named_root_bind")
        .count();
    assert_eq!(
        binds_after_kept, binds_before_kept,
        "kept-name path must not send a new named_root_bind"
    );
    {
        let inner = claimed.state.inner.lock().unwrap();
        let entry = engram_work_source_root_for_claim(
            &inner.engram_work_source_roots,
            &installed_gen1.store,
            &installed_gen1.work_id,
            &installed_gen1.claim_id,
        )
        .expect("kept gen 1 selection retained");
        assert_eq!(entry.generation, gen1.generation);
        assert_eq!(entry.claim_fence, advanced_fence);
        let index = inner.find_session_index(&claimed.session_id).unwrap();
        assert_eq!(
            inner.sessions[index].engram.work_binding.as_ref(),
            Some(&binding_x)
        );
        assert_eq!(
            inner.sessions[index].engram.named_root.as_ref(),
            Some(&root_x)
        );
    }

    // Part 3: Negative control — when the local selection has no confirmed
    // journal basis (unconfirmed), settling a higher-fence orphaned rename must
    // still retire the journal and drop the unconfirmed local selection.
    {
        let mut guard = claimed.transport.named_roots.lock().unwrap();
        guard.as_mut().unwrap().refuse_next = true;
    }
    let second_rename_err = request_naming(
        &claimed,
        label_y,
        Some(&worktree_y2),
        vec![held_y_advanced.clone()],
    )
    .unwrap_err();
    assert!(
        second_rename_err
            .message
            .contains("named_root_binding_refused"),
        "{second_rename_err:?}"
    );
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let journal = inner
            .engram_named_root_journal
            .iter_mut()
            .find(|journal| {
                journal.store == installed_gen1.store && journal.claim_id == installed_gen1.claim_id
            })
            .expect("journal present");
        journal.confirmed = None;
    }
    replace_or_unbind_naming_session(&mut claimed, label_y, false);
    claimed.record_mut(|record| {
        record.session.status = SessionStatus::Active;
        record.active_turn_generation = record.active_turn_generation.saturating_add(1);
        record.engram.work_binding = Some(binding_x.clone());
        record.engram.named_root = Some(root_x.clone());
    });
    let higher_fence = advanced_fence + 2;
    {
        let mut guard = claimed.transport.named_roots.lock().unwrap();
        guard
            .as_mut()
            .unwrap()
            .claim_fences
            .insert(installed_gen1.claim_id.clone(), higher_fence);
    }
    held_y_advanced.items[0].claim_fence = higher_fence;
    held_y_advanced.items[0]
        .control_binding
        .as_mut()
        .unwrap()
        .claim_fence = higher_fence;
    let unconfirmed_err =
        request_naming(&claimed, label_y, Some(&worktree_y2), vec![held_y_advanced]).unwrap_err();
    assert_eq!(unconfirmed_err.status, StatusCode::CONFLICT);
    assert!(
        unconfirmed_err
            .message
            .contains("authoritative recovery settled its pending intent"),
        "{unconfirmed_err:?}"
    );
    let inner = claimed.state.inner.lock().unwrap();
    assert!(
        engram_work_source_root_for_claim(
            &inner.engram_work_source_roots,
            &installed_gen1.store,
            &installed_gen1.work_id,
            &installed_gen1.claim_id,
        )
        .is_none(),
        "unconfirmed prior selection must not be preserved when orphaned rename settles"
    );
    assert!(
        engram_root_journal(
            &inner.engram_named_root_journal,
            &installed_gen1.store,
            &installed_gen1.claim_id,
        )
        .is_none_or(|journal| journal.pending.is_none() && journal.obsolete),
        "unconfirmed journal must retire or compact when orphaned rename settles"
    );
}

#[test]
fn unproven_reporting_identity_or_key_is_refused_without_sending_bind() {
    let fixture = CrossItemPendingBound::setup("unproven-identity", true);
    let original_pending = fixture
        .claimed
        .state
        .inner
        .lock()
        .unwrap()
        .engram_named_root_journal
        .iter()
        .find_map(|journal| journal.pending.clone())
        .expect("pending Bound retained");
    let binds_before = fixture.bind_requests().len();

    for case in [
        "empty_reporter",
        "mismatched_reporter",
        "zero_generation",
        "empty_named_at",
    ] {
        {
            let mut inner = fixture.claimed.state.inner.lock().unwrap();
            let pending = inner
                .engram_named_root_journal
                .iter_mut()
                .find_map(|journal| journal.pending.as_mut())
                .unwrap();
            *pending = original_pending.clone();
            match case {
                "empty_reporter" => pending.reporter.clear(),
                "mismatched_reporter" => pending.root.named_by_session = "other-session".to_owned(),
                "zero_generation" => pending.root.generation = 0,
                "empty_named_at" => pending.root.named_at.clear(),
                _ => unreachable!(),
            }
        }
        let err = fixture
            .retry_naming_with(vec![fixture.held_claims(true, false)])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT, "case={case}: {err:?}");
        assert!(
            err.message.contains("repeating this naming request"),
            "refusal must state whether repeating can resolve it (case={case}): {err:?}"
        );
        assert_eq!(
            fixture.bind_requests().len(),
            binds_before,
            "unproven identity/key must not send a bind (case={case})"
        );
        fixture.assert_active_turn_still_on_x();
        assert!(
            fixture
                .claimed
                .state
                .inner
                .lock()
                .unwrap()
                .engram_work_source_roots
                .is_empty(),
            "case={case}"
        );
    }

    // Restore valid pending intent and remove the worktree: the missing-worktree
    // settlement path still validates identity/key but does not require focus
    // because retirement never touches the active turn's named_root.
    {
        let mut inner = fixture.claimed.state.inner.lock().unwrap();
        let pending = inner
            .engram_named_root_journal
            .iter_mut()
            .find_map(|journal| journal.pending.as_mut())
            .unwrap();
        *pending = original_pending;
    }
    run_git_test_command(
        &fixture.claimed.root,
        &[
            "worktree",
            "remove",
            "--force",
            fixture.worktree_y.to_str().unwrap(),
        ],
    );
    let gone_err = fixture
        .retry_naming_with(vec![fixture.held_claims(false, true)])
        .unwrap_err();
    assert_eq!(gone_err.status, StatusCode::CONFLICT);
    assert!(
        gone_err
            .message
            .contains("the pending binding was settled, but its worktree is gone"),
        "unfocused missing-worktree settlement must remain reachable: {gone_err:?}"
    );
    fixture.assert_active_turn_still_on_x();
}

#[test]
fn negative_controls_preserve_claim_focus_run_and_custody_guards() {
    // Share one fixture across pre-transport negative controls 1-4 (all refuse
    // before sending a bind and leave local state untouched).
    {
        let fixture = CrossItemPendingBound::setup("neg-claim-focus", true);
        let binds_before = fixture.bind_requests().len();

        // 1. Claim not held -> refused.
        let err = fixture
            .retry_naming_with(vec![no_held_claims()])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.message.contains("holds no live claim"), "{err:?}");
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();

        // 2. Claim held but NOT focused while active turn is on X -> still refused.
        let err = fixture
            .retry_naming_with(vec![fixture.held_claims(false, true)])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message
                .contains("focus this claim and start a new turn"),
            "{err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();

        // 3. Ambiguous focus (both Y and X marked focused) -> still refused.
        let err = fixture
            .retry_naming_with(vec![fixture.held_claims(true, true)])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message
                .contains("focus this claim and start a new turn"),
            "{err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();

        // 4. Focus moves from Y to X between the initial held-claims read and
        //    the second recheck inside bind_fresh_engram_source_root_for_naming_until:
        //    must authorize from the newer held read and refuse without sending a bind.
        let err = fixture
            .retry_naming_with(vec![
                fixture.held_claims(true, false),
                fixture.held_claims(false, true),
            ])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message
                .contains("focus this claim and start a new turn"),
            "{err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();
    }

    // 5. Different run_id or root_execution_id vs retained read_binding -> refused before transport.
    for mismatch in ["run_id", "root_execution_id"] {
        let fixture = CrossItemPendingBound::setup(mismatch, true);
        let mut held = fixture.held_claims(true, false);
        let binding_y = held.items[0].control_binding.as_mut().unwrap();
        if mismatch == "run_id" {
            binding_y.run_id = format!("{}-other", binding_y.run_id);
        } else {
            binding_y.root_execution_id = format!("{}-other", binding_y.root_execution_id);
        }
        // Register the alternate run in the mock model so the lifecycle read
        // itself succeeds and the canonical-run custody guard is what refuses.
        {
            let mut guard = fixture.claimed.transport.named_roots.lock().unwrap();
            let model = guard.as_mut().unwrap();
            model.latest.remove(&binding_y.claim_id);
            model
                .read_bindings
                .insert(binding_y.claim_id.clone(), binding_y.clone());
            model
                .runs
                .insert(binding_y.claim_id.clone(), binding_y.run_id.clone());
            model.run_generations.insert(binding_y.run_id.clone(), 2);
        }
        let binds_before = fixture.bind_requests().len();
        let err = fixture.retry_naming_with(vec![held]).unwrap_err();
        assert_eq!(
            err.status,
            StatusCode::CONFLICT,
            "mismatch={mismatch}: {err:?}"
        );
        assert!(
            err.message.contains("canonical run association"),
            "mismatch={mismatch}: {err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();
    }

    // 6. Missing retained read_binding under a changed fence -> refused before transport.
    {
        let fixture = CrossItemPendingBound::setup("neg-no-read-binding", true);
        {
            let mut inner = fixture.claimed.state.inner.lock().unwrap();
            inner.engram_named_root_journal[0].read_binding = None;
        }
        let binds_before = fixture.bind_requests().len();
        let err = fixture
            .retry_naming_with(vec![fixture.held_claims(true, false)])
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(
            err.message.contains("exact canonical run association"),
            "{err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        fixture.assert_active_turn_still_on_x();
    }
}

#[test]
fn exact_recovery_refusals_distinguish_missing_intent_from_changed_claim_association() {
    // 1. Retained pending Bound at fence 1, claim recovered to fence 5:
    //    exact recovery MUST still refuse (custody contract preserved),
    //    and its text must name the changed claim association rather than
    //    claiming no retained intent exists.
    let fixture = CrossItemPendingBound::setup("exact-refusal-fence", true);
    let binds_before = fixture.bind_requests().len();
    naming_store(&fixture.claimed);
    fixture
        .claimed
        .transport
        .replace_held_claims(vec![Ok(fixture.held_claims(true, false))]);
    let changed_err = fixture
        .claimed
        .state
        .name_or_recover_engram_source_root(
            &fixture.claimed.session_id,
            EngramSourceRootRequest {
                work: format!("w-{}", fixture.label_y),
                path: Some(Some(fixture.worktree_y.to_string_lossy().into_owned())),
            },
            Some(fixture.original_event.root.generation),
        )
        .unwrap_err();
    assert_eq!(changed_err.status, StatusCode::CONFLICT);
    assert!(
        !changed_err
            .message
            .contains("requires the original local naming intent or confirmed receipt"),
        "changed fence must not be misreported as missing intent: {changed_err:?}"
    );
    assert!(
        changed_err.message.contains("association changed"),
        "refusal must identify the changed claim association: {changed_err:?}"
    );
    assert!(
        changed_err.message.contains("repeating exact recovery")
            && changed_err
                .message
                .contains("retry the ordinary naming request instead"),
        "same-run fence refresh refusal must state that ordinary naming can resolve it: {changed_err:?}"
    );
    assert_eq!(
        fixture.bind_requests().len(),
        binds_before,
        "exact recovery refusal must not send a bind"
    );

    // 1b. Different canonical run -> must NOT direct caller to ordinary naming.
    {
        let mut diff_run_held = fixture.held_claims(true, false);
        let binding = diff_run_held.items[0].control_binding.as_mut().unwrap();
        binding.run_id = format!("{}-other-run", binding.run_id);
        fixture
            .claimed
            .transport
            .replace_held_claims(vec![Ok(diff_run_held)]);
        let diff_run_err = fixture
            .claimed
            .state
            .name_or_recover_engram_source_root(
                &fixture.claimed.session_id,
                EngramSourceRootRequest {
                    work: format!("w-{}", fixture.label_y),
                    path: Some(Some(fixture.worktree_y.to_string_lossy().into_owned())),
                },
                Some(fixture.original_event.root.generation),
            )
            .unwrap_err();
        assert_eq!(diff_run_err.status, StatusCode::CONFLICT);
        assert!(
            diff_run_err.message.contains("different canonical run")
                && diff_run_err
                    .message
                    .contains("neither repeating exact recovery nor ordinary naming"),
            "{diff_run_err:?}"
        );
        assert!(
            !diff_run_err
                .message
                .contains("retry the ordinary naming request instead"),
            "{diff_run_err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
    }

    // 1c. Missing retained read_binding -> must NOT direct caller to ordinary naming.
    {
        let saved_rb = {
            let mut inner = fixture.claimed.state.inner.lock().unwrap();
            inner.engram_named_root_journal[0].read_binding.take()
        };
        fixture
            .claimed
            .transport
            .replace_held_claims(vec![Ok(fixture.held_claims(true, false))]);
        let missing_rb_err = fixture
            .claimed
            .state
            .name_or_recover_engram_source_root(
                &fixture.claimed.session_id,
                EngramSourceRootRequest {
                    work: format!("w-{}", fixture.label_y),
                    path: Some(Some(fixture.worktree_y.to_string_lossy().into_owned())),
                },
                Some(fixture.original_event.root.generation),
            )
            .unwrap_err();
        assert_eq!(missing_rb_err.status, StatusCode::CONFLICT);
        assert!(
            missing_rb_err
                .message
                .contains("original canonical run association is missing")
                && missing_rb_err
                    .message
                    .contains("repeating exact recovery cannot restore it"),
            "{missing_rb_err:?}"
        );
        assert!(
            !missing_rb_err
                .message
                .contains("retry the ordinary naming request instead"),
            "{missing_rb_err:?}"
        );
        assert_eq!(fixture.bind_requests().len(), binds_before);
        let mut inner = fixture.claimed.state.inner.lock().unwrap();
        inner.engram_named_root_journal[0].read_binding = saved_rb;
    }

    // 2. Retired/obsolete journal -> distinct refusal naming retired intent.
    {
        let mut inner = fixture.claimed.state.inner.lock().unwrap();
        inner.engram_named_root_journal[0].retire(EngramRootRetirement::Unbound);
    }
    fixture
        .claimed
        .transport
        .replace_held_claims(vec![Ok(fixture.held_claims(true, false))]);
    let retired_err = fixture
        .claimed
        .state
        .name_or_recover_engram_source_root(
            &fixture.claimed.session_id,
            EngramSourceRootRequest {
                work: format!("w-{}", fixture.label_y),
                path: Some(Some(fixture.worktree_y.to_string_lossy().into_owned())),
            },
            Some(fixture.original_event.root.generation),
        )
        .unwrap_err();
    assert_eq!(retired_err.status, StatusCode::CONFLICT);
    assert!(
        retired_err.message.contains("no longer active"),
        "{retired_err:?}"
    );
    assert_eq!(fixture.bind_requests().len(), binds_before);

    // 3. Reconciled orphan journal with empty pending and confirmed (retained
    //    only in reconciliation.intent) -> distinct reconciled refusal, never
    //    misreported as missing intent, and sends no bind.
    {
        let mut inner = fixture.claimed.state.inner.lock().unwrap();
        let journal = &mut inner.engram_named_root_journal[0];
        journal.pending = None;
        journal.confirmed = None;
        journal.obsolete = false;
        journal.retirement = None;
        journal.reconciliation = Some(EngramRootReconciliation {
            intent: fixture.original_event.clone(),
            state: EngramNamedRootState::None,
            observed_by: fixture.claimed.session_id.clone(),
            observed_at: "2026-12-15T01:05:00.000Z".to_owned(),
            settled: true,
        });
    }
    fixture
        .claimed
        .transport
        .replace_held_claims(vec![Ok(fixture.held_claims(true, false))]);
    let reconciled_err = fixture
        .claimed
        .state
        .name_or_recover_engram_source_root(
            &fixture.claimed.session_id,
            EngramSourceRootRequest {
                work: format!("w-{}", fixture.label_y),
                path: Some(Some(fixture.worktree_y.to_string_lossy().into_owned())),
            },
            Some(fixture.original_event.root.generation),
        )
        .unwrap_err();
    assert_eq!(reconciled_err.status, StatusCode::CONFLICT);
    assert!(
        !reconciled_err
            .message
            .contains("requires the original local naming intent or confirmed receipt"),
        "reconciled orphan journal must not be misreported as missing intent: {reconciled_err:?}"
    );
    assert!(
        reconciled_err.message.contains("no longer active")
            && reconciled_err.message.contains("reconciled"),
        "{reconciled_err:?}"
    );
    assert_eq!(fixture.bind_requests().len(), binds_before);

    // 4. Genuinely missing journal -> keeps the missing-intent refusal.
    {
        let mut inner = fixture.claimed.state.inner.lock().unwrap();
        inner.engram_named_root_journal.clear();
    }
    fixture
        .claimed
        .transport
        .replace_held_claims(vec![Ok(fixture.held_claims(true, false))]);
    let missing_err = fixture
        .claimed
        .state
        .name_or_recover_engram_source_root(
            &fixture.claimed.session_id,
            EngramSourceRootRequest {
                work: format!("w-{}", fixture.label_y),
                path: Some(Some(fixture.worktree_y.to_string_lossy().into_owned())),
            },
            Some(fixture.original_event.root.generation),
        )
        .unwrap_err();
    assert_eq!(missing_err.status, StatusCode::CONFLICT);
    assert!(
        missing_err
            .message
            .contains("exact named-root recovery requires the original local naming intent or confirmed receipt"),
        "{missing_err:?}"
    );
    assert_ne!(changed_err.message, missing_err.message);
    assert_eq!(fixture.bind_requests().len(), binds_before);
}
