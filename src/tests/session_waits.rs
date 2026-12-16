//! Unified session wait read-model tests (V1–V9):
//! - V1: mixed delegation + test-run waits on one session with full wire fidelity
//! - V2: `all`-mode delegation wait separating satisfied vs live held attention count
//! - V3: `any`-mode delegation wait consumption leaving sibling delegation untouched
//! - V4: follow-up verification-record runs (`resumedAwaitingEvidence`,
//!       `resumeQueuedStartUnknown`, `awaitingRecord`, reused run-id isolation,
//!       and remote run with no local evidence)
//! - V5: missing delegation and test-run records -> `unknown` / `"recordMissing"`
//! - V6: `/api/state` and native/federated `termal_list_sessions`
//!       (`domain_mailbox_participants_with_basis`) parity, `[]` vs `"unavailable"`,
//!       and strict `(origin host, native session id)` isolation
//! - V7: read-only guarantees (no consumption, no prompt, no delta, no seq change),
//!       O(wait) projection/lookup visit counts identical across 1 vs 4 unrelated session,
//!       delegation, and test-run history records, and linear single-pass wait-list
//!       traversal across multiple active owners
//! - V8: exact 1 `SessionWaitsUpdated` on the local UI delta stream (0 on `nativeOnly=1`
//!       peer stream with native demand enabled and positive native-event control, 0 when
//!       unchanged), all ACK writers (`settle.rs`, `binding_retry.rs`, and `unclassified.rs`
//!       with persist-failure isolation/rollback and `POST /api/events/full-state` cut safety),
//!       delegation follow-up reservation insert/release transitions, and SQLite reload consistency
//! - V9: standalone non-federated host (`federation.local == None`) parity with `hostId: null`

use super::*;
use crate::federation::registry::FederationHostIdentity;
use crate::mailbox_peer_session_listing;
use crate::native_test_completion;
use crate::session_waits::{
    SessionWaitDeliveryState, SessionWaitKind, SessionWaitMemberCondition, SessionWaitMemberOrigin,
    SessionWaitMode, SessionWaitRegistrationState, SessionWaitRunEvidence, SessionWaitRunVerdict,
    SessionWaitView, TEST_SESSION_WAIT_LOOKUP_VISITS, TEST_SESSION_WAIT_PROJECTION_VISITS,
    project_all_session_waits_locked, project_session_waits_locked,
};
use crate::test_run::{
    RemoteTestRunFacts, RemoteTestRunIdentity, RemoteTestRunWaitLabel, TestRunNativeOrigin,
    TestRunPreset, TestRunRegistration, TestRunWaitRecord, TestRunWaitRegistrationProgress,
    TestRunWaitRunLabel,
};
use axum::http::StatusCode;

fn make_delegation(
    id: &str,
    parent_session_id: &str,
    child_session_id: &str,
    status: DelegationStatus,
) -> DelegationRecord {
    serde_json::from_value(json!({
        "id": id,
        "parentSessionId": parent_session_id,
        "childSessionId": child_session_id,
        "mode": "reviewer",
        "status": status,
        "title": format!("Delegation {id}"),
        "prompt": "Review",
        "cwd": "/repo",
        "agent": "Codex",
        "model": "gpt-6.2-sol",
        "writePolicy": { "kind": "readOnly" },
        "createdAt": "2026-12-15T06:00:00Z",
        "startedAt": "2026-12-15T06:00:01Z",
        "completedAt": if delegation_is_terminal(status) { json!("2026-12-15T06:01:00Z") } else { Value::Null },
        "reviewResultSubmissionAttempt": 1,
        "result": if delegation_is_terminal(status) {
            json!({
                "delegationId": id,
                "childSessionId": child_session_id,
                "status": status,
                "summary": format!("Finished {id}")
            })
        } else {
            Value::Null
        }
    }))
    .expect("valid test DelegationRecord")
}

fn pause_child_as_held(inner: &mut StateInner, delegation_id: &str, child_session_id: &str) {
    let index = inner.find_session_index(child_session_id).unwrap();
    let child = inner.session_mut_by_index(index).unwrap();
    child.session.status = SessionStatus::Idle;
    child.orchestrator_auto_dispatch_blocked = true;
    queue_prompt_on_record_with_source(
        child,
        PendingPrompt {
            engram_interrupted: false,
            is_engram_retained: false,
            attachments: Vec::new(),
            id: format!("held-prompt-{child_session_id}"),
            timestamp: stamp_now(),
            text: "Held child prompt".to_owned(),
            expanded_text: None,
            source: None,
        },
        Vec::new(),
        QueuedPromptSource::User,
    );
    let delegation_index = inner.indexed_delegation(delegation_id).unwrap();
    let _ = refresh_delegation_from_child_locked(inner, delegation_index);
}

fn make_bound_registration(
    run_id: &str,
    request_identity: &str,
    run_dir: &FsPath,
    owner_session_id: &str,
    verification_record: Option<TestRunVerificationAck>,
) -> TestRunRegistration {
    let locator = test_run_display_path(run_dir);
    let worktree = test_run_display_path(run_dir.parent().unwrap_or(run_dir));
    TestRunRegistration {
        run_id: run_id.to_owned(),
        native_origin: None,
        causal_binding: None,
        typed_launch_admitted: false,
        native_completion: None,
        native_completion_refusal: None,
        source_owner: None,
        project_id: None,
        run_directory: locator.clone(),
        locator_identity: Some(locator),
        worktree: worktree.clone(),
        request_identity: request_identity.to_owned(),
        initiating_session_id: owner_session_id.to_owned(),
        owning_session_id: owner_session_id.to_owned(),
        creator_pid: Some(std::process::id()),
        registered_at: "2026-12-15T06:00:00Z".to_owned(),
        started_at: Some("2026-12-15T06:00:01Z".to_owned()),
        preset: TestRunPreset::Focused,
        detached: Some(false),
        stage_names: vec!["focused".to_owned()],
        declared: None,
        declared_native: None,
        declared_terminal: None,
        work_binding: Some(EngramControlWorkBinding {
            root_execution_id: "root-exec-1".to_owned(),
            work_id: "work-1".to_owned(),
            run_id: "engram-run-1".to_owned(),
            work_revision: 1,
            claim_id: "claim-1".to_owned(),
            claim_fence: 1,
        }),
        named_root: Some(TestRunNamedRoot {
            workspace_id: worktree,
            generation: 1,
        }),
        authority_store: Some(EngramAuthorityStoreKey {
            database_path: PathBuf::from("fixture-store.db"),
            project_id: "fixture-project".to_owned(),
        }),
        validated_unbound: false,
        monitoring_interrupted_at: None,
        verification_record,
        retired_check_disposition: None,
        settlement_notice_undelivered: false,
    }
}

fn make_local_run_label(
    run_id: &str,
    run_dir: &FsPath,
    worktree: &FsPath,
    owner_session_id: &str,
    request_identity: Option<&str>,
    registration_backed: bool,
    record_follow_up: bool,
) -> TestRunWaitRunLabel {
    let mut progress = TestRunWaitRegistrationProgress::default();
    progress.indexed = record_follow_up;
    progress.record_follow_up = record_follow_up;
    TestRunWaitRunLabel {
        remote: None,
        observation: None,
        run_id: run_id.to_owned(),
        run_dir: test_run_display_path(run_dir),
        preset: TestRunPreset::Focused,
        worktree: test_run_display_path(worktree),
        owner_session_id: Some(owner_session_id.to_owned()),
        started_at: Some("2026-12-15T06:00:01Z".to_owned()),
        request_identity: request_identity.map(str::to_owned),
        locator_identity: request_identity.map(|_| test_run_display_path(run_dir)),
        registration_backed,
        registration_progress: progress,
    }
}

fn drain_session_wait_deltas(rx: &mut tokio::sync::broadcast::Receiver<String>) -> Vec<DeltaEvent> {
    let mut events = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event @ DeltaEvent::SessionWaitsUpdated { .. }) =
            serde_json::from_str::<DeltaEvent>(&payload)
        {
            events.push(event);
        }
    }
    events
}

fn drain_native_events(
    rx: &mut tokio::sync::broadcast::Receiver<NativeSseStreamEvent>,
) -> (usize, Vec<DeltaEvent>) {
    let mut total = 0usize;
    let mut wait_deltas = Vec::new();
    while let Ok(item) = rx.try_recv() {
        total += 1;
        if let NativeSseStreamEvent::Delta(payload) = item
            && let Ok(event @ DeltaEvent::SessionWaitsUpdated { .. }) =
                serde_json::from_str::<DeltaEvent>(&payload)
        {
            wait_deltas.push(event);
        }
    }
    (total, wait_deltas)
}

fn enable_native_only_demand(state: &AppState) {
    state
        .state_broadcast_senders
        .native_only_subscribers
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert!(state.state_broadcast_senders.native_only_demand());
}

async fn get_api_state(state: &AppState) -> Value {
    let app = app_router(state.clone());
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/state")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn v1_v9_one_session_projects_mixed_delegation_and_test_run_waits_with_and_without_federation()
 {
    for configured_federation in [true, false] {
        let state = test_app_state();
        let root = state
            .test_temp_root
            .as_ref()
            .unwrap()
            .path()
            .join(format!("v1-fed-{configured_federation}"));
        fs::create_dir_all(&root).unwrap();
        let project_id = create_test_project(&state, &root, "MixedWaits");
        let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
        let child_a = create_test_project_session(&state, Agent::Codex, &project_id, &root);
        let child_b = create_test_project_session(&state, Agent::Claude, &project_id, &root);
        let run_dir = root.join(".git").join("review-runs").join("test-v1-run");
        fs::create_dir_all(&run_dir).unwrap();

        let (expected_host_id, expected_host_gen) = {
            let mut inner = state.inner.lock().unwrap();
            if configured_federation {
                prepare_federation_boot(&mut inner, state.persistence_path.as_path(), &mut None)
                    .unwrap();
                assert!(inner.federation.local.is_some());
            } else {
                inner.federation.local = None;
            }
            let expected = inner
                .federation
                .local
                .as_ref()
                .map(|id| (Some(id.host_id.clone()), Some(id.host_generation)))
                .unwrap_or((None, None));
            inner.delegations.push(make_delegation(
                "del-1",
                &owner,
                &child_a,
                DelegationStatus::Completed,
            ));
            inner.delegations.push(make_delegation(
                "del-2",
                &owner,
                &child_b,
                DelegationStatus::Running,
            ));
            inner.delegation_waits.push(DelegationWaitRecord {
                id: "wait-del-1".to_owned(),
                parent_session_id: owner.clone(),
                delegation_ids: vec!["del-1".to_owned(), "del-2".to_owned()],
                mode: DelegationWaitMode::All,
                created_at: "2026-12-15T06:00:00Z".to_owned(),
                title: Some("Review pair".to_owned()),
            });
            let reg = make_bound_registration("test-v1-run", "req-v1", &run_dir, &owner, None);
            inner
                .test_run_registrations
                .insert("test-v1-run".to_owned(), reg);
            inner.test_runs.registered.insert("test-v1-run".to_owned());
            inner.test_run_waits.push(TestRunWaitRecord {
                id: "wait-run-1".to_owned(),
                session_id: owner.clone(),
                run_ids: vec!["test-v1-run".to_owned()],
                mode: DelegationWaitMode::All,
                created_at: "2026-12-15T06:01:00Z".to_owned(),
                title: Some("Focused check".to_owned()),
                runs: vec![make_local_run_label(
                    "test-v1-run",
                    &run_dir,
                    &root,
                    &owner,
                    Some("req-v1"),
                    true,
                    false,
                )],
            });
            state.commit_locked(&mut inner).unwrap();
            expected
        };

        let body = get_api_state(&state).await;
        let views: Vec<SessionWaitView> =
            serde_json::from_value(body["sessionWaits"][&owner].clone()).unwrap();
        assert_eq!(views.len(), 2);

        assert_eq!(views[0].wait_id, "wait-del-1");
        assert_eq!(views[0].kind, SessionWaitKind::Delegations);
        assert_eq!(views[0].session_id, owner);
        assert_eq!(views[0].project_id.as_deref(), Some(project_id.as_str()));
        assert_eq!(views[0].host_id, expected_host_id);
        assert_eq!(views[0].host_generation, expected_host_gen);
        assert_eq!(views[0].mode, SessionWaitMode::All);
        assert_eq!(views[0].title.as_deref(), Some("Review pair"));
        assert_eq!(views[0].satisfied_count, 1);
        assert_eq!(views[0].attention_count, 0);
        assert_eq!(views[0].total_count, 2);
        assert_eq!(views[0].members[0].id, "del-1");
        assert_eq!(
            views[0].members[0].condition,
            SessionWaitMemberCondition::Satisfied
        );
        assert_eq!(views[0].members[0].reason, "completed");
        assert_eq!(views[0].members[1].id, "del-2");
        assert_eq!(
            views[0].members[1].condition,
            SessionWaitMemberCondition::Outstanding
        );
        assert_eq!(views[0].members[1].reason, "running");

        assert_eq!(views[1].wait_id, "wait-run-1");
        assert_eq!(views[1].kind, SessionWaitKind::TestRuns);
        assert_eq!(views[1].host_id, expected_host_id);
        assert_eq!(views[1].host_generation, expected_host_gen);
        assert_eq!(views[1].registration, SessionWaitRegistrationState::Pending);
        assert_eq!(
            views[1].delivery,
            SessionWaitDeliveryState::AwaitingCondition
        );
        assert_eq!(views[1].members.len(), 1);
        assert_eq!(views[1].members[0].id, "test-v1-run");
        assert_eq!(
            views[1].members[0].condition,
            SessionWaitMemberCondition::Outstanding
        );
        assert_eq!(views[1].members[0].reason, "running");
        assert_eq!(
            views[1].members[0].verdict,
            Some(SessionWaitRunVerdict::None)
        );
        assert_eq!(
            views[1].members[0].evidence,
            Some(SessionWaitRunEvidence::Unknown)
        );
        assert_eq!(views[1].members[0].awaiting_record, Some(false));
    }
}

#[test]
fn v2_v3_v5_delegation_wait_separates_held_attention_from_done_and_clears_on_consume_or_missing() {
    let state = test_app_state();
    let owner = test_session_id(&state, Agent::Codex);
    let child_done = test_session_id(&state, Agent::Codex);
    let child_held = test_session_id(&state, Agent::Claude);
    let child_run = test_session_id(&state, Agent::Codex);

    // V2(a): all-mode wait over 3 reviews: 1 terminal, 1 live hold, 1 running.
    {
        let mut inner = state.inner.lock().unwrap();
        let owner_idx = inner.find_session_index(&owner).unwrap();
        inner
            .session_mut_by_index(owner_idx)
            .unwrap()
            .session
            .status = SessionStatus::Active;
        inner.delegations.push(make_delegation(
            "d-done",
            &owner,
            &child_done,
            DelegationStatus::Completed,
        ));
        inner.delegations.push(make_delegation(
            "d-held",
            &owner,
            &child_held,
            DelegationStatus::Running,
        ));
        inner.delegations.push(make_delegation(
            "d-run",
            &owner,
            &child_run,
            DelegationStatus::Running,
        ));
        pause_child_as_held(&mut inner, "d-held", &child_held);
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "w-all-3".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["d-done".to_owned(), "d-held".to_owned(), "d-run".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let snap = state.snapshot();
    let views = snap
        .session_waits
        .get(&owner)
        .expect("wait should stay listed");
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].satisfied_count, 1);
    assert_eq!(views[0].attention_count, 1);
    assert_eq!(views[0].total_count, 3);
    assert_eq!(
        views[0].members[1].condition,
        SessionWaitMemberCondition::NeedsAttention
    );
    assert_eq!(views[0].members[1].reason, "held");

    // V2(b): 2-member all-mode wait (1 terminal + 1 live hold) wakes parent once and leaves list.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegation_waits[0].delegation_ids = vec!["d-done".to_owned(), "d-held".to_owned()];
        let _ = refresh_delegation_waits_locked(&mut inner);
        state.commit_locked(&mut inner).unwrap();
    }
    let snap = state.snapshot();
    assert!(!snap.session_waits.contains_key(&owner));
    {
        let inner = state.inner.lock().unwrap();
        let owner_idx = inner.find_session_index(&owner).unwrap();
        assert_eq!(inner.sessions[owner_idx].queued_prompts.len(), 1);
    }

    // V3: any-mode wait consumed by first member leaves second delegation untouched.
    let child_any_1 = test_session_id(&state, Agent::Codex);
    let child_any_2 = test_session_id(&state, Agent::Claude);
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations.push(make_delegation(
            "d-any-1",
            &owner,
            &child_any_1,
            DelegationStatus::Completed,
        ));
        inner.delegations.push(make_delegation(
            "d-any-2",
            &owner,
            &child_any_2,
            DelegationStatus::Running,
        ));
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "w-any".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["d-any-1".to_owned(), "d-any-2".to_owned()],
            mode: DelegationWaitMode::Any,
            created_at: "2026-12-15T06:02:00Z".to_owned(),
            title: None,
        });
        let _ = refresh_delegation_waits_locked(&mut inner);
        state.commit_locked(&mut inner).unwrap();
    }
    let snap = state.snapshot();
    assert!(!snap.session_waits.contains_key(&owner));
    {
        let inner = state.inner.lock().unwrap();
        let idx2 = inner.indexed_delegation("d-any-2").unwrap();
        assert_eq!(inner.delegations[idx2].status, DelegationStatus::Running);
    }

    // V5 + V2(c): missing delegation record shows condition=unknown, reason=recordMissing before
    // refresh, and leaves published list once refresh consumes the wait.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "w-missing".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["d-does-not-exist".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:03:00Z".to_owned(),
            title: None,
        });
        state.commit_locked(&mut inner).unwrap();
    }
    let snap = state.snapshot();
    let missing_view = &snap.session_waits[&owner][0];
    assert_eq!(
        missing_view.members[0].condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(missing_view.members[0].reason, "recordMissing");
    {
        let mut inner = state.inner.lock().unwrap();
        let _ = refresh_delegation_waits_locked(&mut inner);
        state.commit_locked(&mut inner).unwrap();
    }
    assert!(!state.snapshot().session_waits.contains_key(&owner));
}

#[test]
fn v4_v5_test_run_follow_up_evidence_reused_run_id_isolation_and_remote_origin() {
    let state = test_app_state();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v4-test-runs");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "FollowUp");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let dir_a = root.join(".git").join("review-runs").join("run-a");
    let dir_b = root.join(".git").join("review-runs").join("run-b");
    let dir_reused = root.join(".git").join("review-runs").join("run-reused");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::create_dir_all(&dir_reused).unwrap();

    let reg_a = make_bound_registration("run-a", "req-a", &dir_a, &owner, None);
    let reg_b = make_bound_registration(
        "run-b",
        "req-b",
        &dir_b,
        &owner,
        Some(TestRunVerificationAck::BindingRetry {
            wait: None,
            body_digest: "digest-b".to_owned(),
        }),
    );
    // Replacement registration under reused run_id has DIFFERENT request_identity and already Settled!
    let reg_reused_replacement = make_bound_registration(
        "run-reused",
        "req-replacement",
        &dir_reused,
        &owner,
        Some(TestRunVerificationAck::Settled {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-stolen".to_owned(),
                producer: "engram".to_owned(),
                verifications: vec![EngramVerificationRecordVerification {
                    stage: "focused".to_owned(),
                    record_id: "rec-stolen".to_owned(),
                }],
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-stolen".to_owned(),
        }),
    );

    let remote_host = FederationHostIdentity {
        host_id: "932a546b-4ab2-49a7-a5cb-499cbfac2eab".to_owned(),
        host_generation: 2,
    };
    let remote_identity = RemoteTestRunIdentity {
        origin: TestRunNativeOrigin {
            host: remote_host.clone(),
            native_session_id: "session-remote-1".to_owned(),
            native_creation_id: "creation-remote-1".to_owned(),
            project_id: project_id.clone(),
            project_scope: Some("github.com/grlap/TermAl".to_owned()),
            causal_request: None,
        },
        run_id: "run-remote".to_owned(),
        request_identity: "req-remote".to_owned(),
        locator_identity: "loc-remote".to_owned(),
        started_at: Some("2026-12-15T06:00:01Z".to_owned()),
    };
    let remote_completion: native_test_completion::Completion = serde_json::from_value(json!({
        "schema_version": 1,
        "origin": {
            "host_id": "932a546b-4ab2-49a7-a5cb-499cbfac2eab",
            "runner_session_id": "session-remote-1"
        },
        "run_id": "run-remote",
        "mode": "full",
        "result": {
            "verdict": "PASS",
            "terminal": true,
            "exit": 0,
            "reason": ""
        },
        "input": {},
        "finished_at": "2026-12-15T06:05:00Z"
    }))
    .unwrap();

    {
        let mut inner = state.inner.lock().unwrap();
        prepare_federation_boot(&mut inner, state.persistence_path.as_path(), &mut None).unwrap();
        let local_id = inner.federation.local.clone().expect("local federation id");
        inner.preferences.federation.enabled = true;
        inner.preferences.federation.role = FederationRole::Central;
        inner.preferences.federation.central = Some(local_id);
        inner.federation_durable = true;
        let peer_record: FederationPeerRecord = serde_json::from_value(json!({
            "identity": {
                "hostId": remote_host.host_id,
                "hostGeneration": remote_host.host_generation
            },
            "enrollmentGeneration": 1,
            "recordGeneration": 1,
            "transportGeneration": 1,
            "displayName": "WinB",
            "platform": "windows",
            "arch": "x86_64",
            "endpoint": {
                "sshHost": "winb.example",
                "sshUser": "tester",
                "sshPort": 22,
                "knownHostsRef": "known-hosts-winb",
                "hostKeyRef": "host-key-winb",
                "satelliteFederationPort": 18787,
                "centralFederationPort": 18788,
                "satelliteReverseForwardPort": 18789
            },
            "pairCapabilityRef": "cap-ref-winb",
            "profile": {
                "protocolVersion": 1,
                "schemaVersion": "1",
                "binarySha256": "0".repeat(64),
                "toolchainIdentity": "rustc-test"
            },
            "capacity": {
                "maxSessions": 4,
                "buildSlots": 1,
                "gateSlots": 1
            },
            "membership": "active",
            "verification": null
        }))
        .unwrap();
        inner
            .federation
            .peers
            .insert(remote_host.host_id.clone(), peer_record);
        let project = inner
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .unwrap();
        project.engram = Some(
            serde_json::from_value(json!({
                "authorityStoreKey": {
                    "databasePath": "fixture-store.db",
                    "projectId": "github.com/grlap/TermAl"
                }
            }))
            .unwrap(),
        );
        let owner_creation_id = inner.sessions[inner.find_session_index(&owner).unwrap()]
            .federation_native_creation_id
            .clone();

        inner
            .test_run_registrations
            .insert("run-a".to_owned(), reg_a.clone());
        inner
            .test_run_registrations
            .insert("run-b".to_owned(), reg_b.clone());
        inner
            .test_run_registrations
            .insert("run-reused".to_owned(), reg_reused_replacement);
        inner.test_runs.registered.insert("run-a".to_owned());
        inner.test_runs.registered.insert("run-b".to_owned());
        inner.test_runs.registered.insert("run-reused".to_owned());

        let mut remote_label =
            make_local_run_label("run-remote", &root, &root, &owner, None, false, false);
        remote_label.remote = Some(RemoteTestRunWaitLabel {
            host: remote_host.clone(),
            project_id: project_id.clone(),
            creation_id: owner_creation_id,
            project_scope: Some("github.com/grlap/TermAl".to_owned()),
            identity: Some(remote_identity.clone()),
            facts: Some(RemoteTestRunFacts {
                identity: remote_identity,
                completion: Some(remote_completion),
                conflict: None,
                identity_conflict: false,
            }),
            detail: "passed".to_owned(),
            confirmed: true,
        });

        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-followup".to_owned(),
            session_id: owner.clone(),
            run_ids: vec![
                "run-a".to_owned(),
                "run-b".to_owned(),
                "run-reused".to_owned(),
                "run-missing".to_owned(),
                "run-remote".to_owned(),
            ],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: Some("Follow-up check".to_owned()),
            runs: vec![
                make_local_run_label("run-a", &dir_a, &root, &owner, Some("req-a"), true, true),
                make_local_run_label("run-b", &dir_b, &root, &owner, Some("req-b"), true, true),
                make_local_run_label(
                    "run-reused",
                    &dir_reused,
                    &root,
                    &owner,
                    Some("req-original"),
                    true,
                    true,
                ),
                make_local_run_label("run-missing", &root, &root, &owner, None, false, false),
                remote_label,
            ],
        });
        inner.test_runs.scanned_once = true;
        state.commit_locked(&mut inner).unwrap();
    }

    // Resolve run-a as Rejected via the real settle.rs ACK writer while run-b stays pending.
    enable_native_only_demand(&state);
    let before_seq = state.snapshot().session_waits_seq;
    let before_rev = state.snapshot().revision;
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let mut native_rx = state
        .state_broadcast_senders
        .native_stream_events
        .subscribe();
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Rejected {
            detail: "claim expired".to_owned(),
            producer_body_digest: None,
        },
    );

    // V8: ACK writer publishes exactly 1 local UI delta (0 on nativeOnly=1 peer stream
    // with active native demand) and advances session_waits_seq at unchanged revision.
    let deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas.len(), 1);
    let (_, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_wait_deltas.is_empty());
    let snap = state.snapshot();
    assert_eq!(snap.revision, before_rev);
    assert!(snap.session_waits_seq > before_seq);

    let view = &snap.session_waits[&owner][0];
    assert_eq!(
        view.registration,
        SessionWaitRegistrationState::ResumedAwaitingEvidence
    );
    assert_eq!(
        view.delivery,
        SessionWaitDeliveryState::ResumeQueuedStartUnknown
    );

    // run-a: rejected evidence while wait still holds its follow-up delivery slot (awaitingRecord=true)
    assert_eq!(view.members[0].id, "run-a");
    assert_eq!(
        view.members[0].evidence,
        Some(SessionWaitRunEvidence::Rejected)
    );
    assert_eq!(view.members[0].awaiting_record, Some(true));

    // run-b: still pending, awaitingRecord=true
    assert_eq!(view.members[1].id, "run-b");
    assert_eq!(
        view.members[1].evidence,
        Some(SessionWaitRunEvidence::Pending)
    );
    assert_eq!(view.members[1].awaiting_record, Some(true));

    // run-reused: replacement run under reused run_id MUST NOT lend Settled evidence
    assert_eq!(view.members[2].id, "run-reused");
    assert_ne!(
        view.members[2].evidence,
        Some(SessionWaitRunEvidence::Settled)
    );
    assert_eq!(
        view.members[2].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    // V5: missing run record -> unknown / recordMissing
    assert_eq!(view.members[3].id, "run-missing");
    assert_eq!(
        view.members[3].condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(view.members[3].reason, "recordMissing");

    // V4: remote run with Pass verdict -> origin=remote and evidence=None (no fabricated local evidence)
    assert_eq!(view.members[4].id, "run-remote");
    assert_eq!(
        view.members[4].origin,
        SessionWaitMemberOrigin::Remote {
            host_id: "932a546b-4ab2-49a7-a5cb-499cbfac2eab".to_owned(),
            host_generation: 2,
        }
    );
    assert_eq!(
        view.members[4].condition,
        SessionWaitMemberCondition::Satisfied
    );
    assert_eq!(view.members[4].verdict, Some(SessionWaitRunVerdict::Pass));
    assert_eq!(view.members[4].evidence, None);
    assert_eq!(view.members[4].awaiting_record, None);

    // Low 1 (V4): running the producer's follow-up refresh clears awaitingRecord on
    // the already-rejected member (and on the mismatched reused-id member) while the
    // sibling with pending BindingRetry evidence keeps the wait alive with awaitingRecord=true.
    let refresh_seq_before = state.snapshot().session_waits_seq;
    let _ = state.refresh_test_run_waits();
    let refresh_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(refresh_deltas.len(), 1);
    let after_refresh = state.snapshot();
    assert!(after_refresh.session_waits_seq > refresh_seq_before);
    let refreshed = after_refresh
        .session_waits
        .get(&owner)
        .and_then(|waits| waits.iter().find(|wait| wait.wait_id == "w-followup"))
        .expect("w-followup must stay alive while run-b still awaits verification record");
    assert_eq!(
        refreshed.registration,
        SessionWaitRegistrationState::ResumedAwaitingEvidence
    );
    assert_eq!(refreshed.members[0].id, "run-a");
    assert_eq!(
        refreshed.members[0].evidence,
        Some(SessionWaitRunEvidence::Rejected)
    );
    assert_eq!(refreshed.members[0].awaiting_record, Some(false));
    assert_eq!(refreshed.members[1].id, "run-b");
    assert_eq!(
        refreshed.members[1].evidence,
        Some(SessionWaitRunEvidence::Pending)
    );
    assert_eq!(refreshed.members[1].awaiting_record, Some(true));
    assert_eq!(refreshed.members[2].id, "run-reused");
    assert_eq!(refreshed.members[2].awaiting_record, Some(false));

    // Remote non-verdict states map confirmed identity-only, relay unavailable,
    // unsupported origin, and fresh unconfirmed states honestly (never falsely "running").
    {
        let mut inner = state.inner.lock().unwrap();
        let owner_creation_id = inner.sessions[inner.find_session_index(&owner).unwrap()]
            .federation_native_creation_id
            .clone();
        let make_remote = |run_id: &str, confirmed: bool, detail: &str| {
            let mut label = make_local_run_label(run_id, &root, &root, &owner, None, false, false);
            label.remote = Some(RemoteTestRunWaitLabel {
                host: remote_host.clone(),
                project_id: project_id.clone(),
                creation_id: owner_creation_id.clone(),
                project_scope: Some("github.com/grlap/TermAl".to_owned()),
                identity: None,
                facts: None,
                detail: detail.to_owned(),
                confirmed,
            });
            label
        };
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-remote-states".to_owned(),
            session_id: owner.clone(),
            run_ids: vec![
                "r-pending".to_owned(),
                "r-unavailable".to_owned(),
                "r-unsupported".to_owned(),
                "r-unconfirmed".to_owned(),
            ],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:02:00Z".to_owned(),
            title: None,
            runs: vec![
                make_remote(
                    "r-pending",
                    true,
                    "result_not_pass: native completion is pending",
                ),
                make_remote(
                    "r-unavailable",
                    true,
                    "association_stale: authenticated native completion is unavailable; wait remains pending",
                ),
                make_remote(
                    "r-unsupported",
                    false,
                    "producer_unsupported: the origin does not expose native completion observations",
                ),
                make_remote(
                    "r-unconfirmed",
                    false,
                    "association_stale: awaiting authenticated native origin facts",
                ),
            ],
        });
        state.commit_locked(&mut inner).unwrap();
    }
    let remote_snap = state.snapshot();
    let remote_view = remote_snap.session_waits[&owner]
        .iter()
        .find(|w| w.wait_id == "w-remote-states")
        .unwrap();
    assert_eq!(
        remote_view.members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(remote_view.members[0].reason, "completionPending");
    assert_eq!(
        remote_view.members[0].verdict,
        Some(SessionWaitRunVerdict::None)
    );
    assert_eq!(
        remote_view.members[1].condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(remote_view.members[1].reason, "observationUnavailable");
    assert_eq!(
        remote_view.members[1].verdict,
        Some(SessionWaitRunVerdict::None)
    );
    assert_eq!(
        remote_view.members[2].condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(remote_view.members[2].reason, "producerUnsupported");
    assert_eq!(
        remote_view.members[2].verdict,
        Some(SessionWaitRunVerdict::None)
    );
    assert_eq!(
        remote_view.members[3].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(remote_view.members[3].reason, "unconfirmed");
    assert_eq!(
        remote_view.members[3].verdict,
        Some(SessionWaitRunVerdict::None)
    );

    // V5 (discovery artifact loss): an indexed discovery-only launcher run retains
    // an uncompacted raw Running row in `test_run_compacted`. If its directory
    // disappears while a sibling keeps an all-mode wait pending, rescanning must
    // publish `unknown`/`recordMissing` rather than stale `outstanding`/`running`.
    let write_running_discovery = |run_id: &str| -> PathBuf {
        let dir = root.join(".git").join("review-runs").join(run_id);
        fs::create_dir_all(&dir).unwrap();
        let req = json!({
            "runId": run_id,
            "root": test_run_display_path(&root),
            "owner": owner,
            "creatorPid": std::process::id(),
            "started": "2026-12-15T06:00:00.000Z",
            "full": false,
            "detached": false,
            "input": "commit",
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}]
        });
        let res = json!({
            "runId": run_id,
            "state": "running",
            "pid": std::process::id(),
            "started": "2026-12-15T06:00:00.000Z",
            "full": false,
            "stages": [{
                "name": "focused",
                "state": "running",
                "started": "2026-12-15T06:00:01.000Z",
                "command": ["cargo", "test"]
            }]
        });
        fs::write(dir.join("request.json"), serde_json::to_vec(&req).unwrap()).unwrap();
        fs::write(dir.join("results.json"), serde_json::to_vec(&res).unwrap()).unwrap();
        dir
    };
    let lost_dir = write_running_discovery("test-disc-lost");
    let _live_dir = write_running_discovery("test-disc-live");
    assert!(state.refresh_test_runs());
    let disc_wait = state
        .create_test_run_wait(
            &owner,
            serde_json::from_value(json!({
                "runIds": ["test-disc-lost", "test-disc-live"],
                "mode": "all"
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(!disc_wait.resume_prompt_queued);
    {
        let inner = state.inner.lock().unwrap();
        let retained = inner
            .test_run_compacted
            .get("test-disc-lost")
            .expect("discovery scan should retain uncompacted identity row");
        assert!(!retained.compacted);
        assert_eq!(retained.summary.state, TestRunState::Running);
    }
    let _ = drain_session_wait_deltas(&mut rx);
    fs::remove_dir_all(&lost_dir).unwrap();
    assert!(state.refresh_test_runs());

    let loss_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(
        loss_deltas.len(),
        1,
        "dropping a waited discovery run directory must publish one wait update"
    );
    let after_loss = state.snapshot();
    let disc_view = after_loss.session_waits[&owner]
        .iter()
        .find(|w| w.wait_id == disc_wait.wait.id)
        .expect("pending sibling must keep discovery wait listed");
    assert_eq!(disc_view.members[0].id, "test-disc-lost");
    assert_eq!(
        disc_view.members[0].condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(disc_view.members[0].reason, "recordMissing");
    assert_eq!(
        disc_view.members[0].verdict,
        Some(SessionWaitRunVerdict::Unknown)
    );
    assert_eq!(disc_view.members[1].id, "test-disc-live");
    assert_eq!(
        disc_view.members[1].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(disc_view.members[1].reason, "running");
}

#[tokio::test]
async fn v6_agent_inventory_matches_api_state_and_distinguishes_empty_from_unavailable() {
    let state = test_app_state();
    let owner = test_session_id(&state, Agent::Codex);
    let idle_peer = test_session_id(&state, Agent::Claude);
    let child = test_session_id(&state, Agent::Codex);

    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations.push(make_delegation(
            "del-v6",
            &owner,
            &child,
            DelegationStatus::Running,
        ));
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "wait-v6".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["del-v6".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: Some("V6 parity".to_owned()),
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let api_state = get_api_state(&state).await;
    assert!(api_state.get("sessionWaits").unwrap().is_object());
    let rows = mailbox_peer_session_listing(&api_state, false);
    let owner_row = rows.iter().find(|row| row["sessionId"] == owner).unwrap();
    let idle_row = rows
        .iter()
        .find(|row| row["sessionId"] == idle_peer)
        .unwrap();

    // Exact serialized equality between /api/state sessionWaits and termal_list_sessions row.
    assert_eq!(owner_row["waits"], api_state["sessionWaits"][&owner]);
    // Known empty session on W1 host gets `[]`, never `"unavailable"`.
    assert_eq!(idle_row["waits"], json!([]));

    // Older host without `sessionWaits` field returns `"unavailable"`.
    let mut legacy_state = api_state.clone();
    legacy_state.as_object_mut().unwrap().remove("sessionWaits");
    let legacy_rows = mailbox_peer_session_listing(&legacy_state, false);
    let legacy_owner = legacy_rows
        .iter()
        .find(|row| row["sessionId"] == owner)
        .unwrap();
    assert_eq!(legacy_owner["waits"], json!("unavailable"));

    // Remote mirrored session sharing a local session ID never inherits local waits.
    let mut remote_state = api_state.clone();
    remote_state["sessions"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id": owner,
            "name": "Mirrored Remote",
            "agent": "Codex",
            "status": "idle",
            "remoteId": "remote-winb"
        }));
    let mixed_rows = mailbox_peer_session_listing(&remote_state, false);
    let remote_row = mixed_rows
        .iter()
        .find(|row| row["name"] == "Mirrored Remote")
        .unwrap();
    assert_eq!(remote_row["waits"], json!("unavailable"));

    // Federated `domain_mailbox_participants_with_basis` via `TermalDelegationMcpBridge::tool_list_sessions`:
    // two directory participants on different hosts share the same `localSessionId` (`owner`).
    // Local host rows match `/api/state.sessionWaits` (or `[]` when empty); foreign host rows
    // return `"unavailable"` with zero extra federation traffic (exact 2 GET requests).
    let central_identity = FederationHostIdentity {
        host_id: "8c5466d3-f0ef-4a01-99e9-b7b60c82b896".to_owned(),
        host_generation: 1,
    };
    let remote_host_id = "932a546b-4ab2-49a7-a5cb-499cbfac2eab".to_owned();
    let local_owner_binding = FederationMailboxBinding {
        central: central_identity.clone(),
        identity: FederationSessionIdentity {
            host_id: central_identity.host_id.clone(),
            session_id: owner.clone(),
            creation_id: "creation-local-owner".to_owned(),
        },
        placement_generation: 1,
    };
    let local_idle_binding = FederationMailboxBinding {
        central: central_identity.clone(),
        identity: FederationSessionIdentity {
            host_id: central_identity.host_id.clone(),
            session_id: idle_peer.clone(),
            creation_id: "creation-local-idle".to_owned(),
        },
        placement_generation: 1,
    };
    let foreign_same_id_binding = FederationMailboxBinding {
        central: central_identity.clone(),
        identity: FederationSessionIdentity {
            host_id: remote_host_id.clone(),
            session_id: owner.clone(),
            creation_id: "creation-foreign-same-id".to_owned(),
        },
        placement_generation: 1,
    };
    let local_owner_participant_id = local_owner_binding.participant_key();
    let local_idle_participant_id = local_idle_binding.participant_key();
    let foreign_participant_id = foreign_same_id_binding.participant_key();

    let mut federated_state = api_state.clone();
    federated_state["preferences"]["federation"] = json!({
        "enabled": true,
        "role": "central",
        "central": central_identity,
    });
    for session in federated_state["sessions"].as_array_mut().unwrap() {
        if session["id"] == owner {
            session["mailboxParticipantId"] = json!(local_owner_participant_id);
        } else if session["id"] == idle_peer {
            session["mailboxParticipantId"] = json!(local_idle_participant_id);
        }
    }
    let directory = json!({
        "participants": [
            FederationMailboxParticipant {
                session_id: local_owner_participant_id.clone(),
                binding: local_owner_binding,
                host_name: "Central".to_owned(),
                name: "Local::Owner".to_owned(),
                role: Some("Coder".to_owned()),
                role_authoritative: Some(true),
            },
            FederationMailboxParticipant {
                session_id: local_idle_participant_id.clone(),
                binding: local_idle_binding,
                host_name: "Central".to_owned(),
                name: "Local::Idle".to_owned(),
                role: None,
                role_authoritative: Some(true),
            },
            FederationMailboxParticipant {
                session_id: foreign_participant_id.clone(),
                binding: foreign_same_id_binding,
                host_name: "WinB".to_owned(),
                name: "WinB::SameNativeId".to_owned(),
                role: Some("Runner".to_owned()),
                role_authoritative: Some(true),
            },
        ],
        "unavailableHosts": []
    });
    let expected_directory_path =
        format!("/api/sessions/{owner}/mailboxes/directory?includeRole=true");
    let state_for_bridge = federated_state.clone();
    let dir_for_bridge = directory.clone();
    let expected_dir_clone = expected_directory_path.clone();
    let recorded_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded_paths_server = Arc::clone(&recorded_paths);
    let mock_router = axum::Router::new().fallback(
        move |axum::extract::OriginalUri(uri): axum::extract::OriginalUri| {
            let state_body = state_for_bridge.clone();
            let dir_body = dir_for_bridge.clone();
            let expected_dir = expected_dir_clone.clone();
            let recorded = Arc::clone(&recorded_paths_server);
            async move {
                let path = uri
                    .path_and_query()
                    .map(|pq| pq.as_str().to_owned())
                    .unwrap_or_default();
                recorded.lock().unwrap().push(path.clone());
                if path == "/api/state" {
                    (StatusCode::OK, axum::Json(state_body))
                } else if path == expected_dir {
                    (StatusCode::OK, axum::Json(dir_body))
                } else {
                    (StatusCode::NOT_FOUND, axum::Json(json!({"error": path})))
                }
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });
    let base_url = format!("http://{addr}");
    let owner_for_bridge = owner.clone();
    let listing = tokio::task::spawn_blocking(move || {
        let bridge = TermalDelegationMcpBridge::new(owner_for_bridge, base_url).unwrap();
        bridge.tool_list_sessions(json!({})).unwrap()
    })
    .await
    .unwrap();
    server_handle.abort();
    assert_eq!(
        recorded_paths.lock().unwrap().as_slice(),
        &["/api/state".to_owned(), expected_directory_path]
    );

    let listed = listing["sessions"].as_array().unwrap();
    let fed_local_owner = listed
        .iter()
        .find(|row| row["sessionId"] == local_owner_participant_id)
        .expect("local owner participant should be listed");
    let fed_local_idle = listed
        .iter()
        .find(|row| row["sessionId"] == local_idle_participant_id)
        .expect("local idle participant should be listed");
    let fed_foreign_same_id = listed
        .iter()
        .find(|row| row["sessionId"] == foreign_participant_id)
        .expect("foreign participant sharing native id should be listed");
    assert_eq!(fed_local_owner["waits"], api_state["sessionWaits"][&owner]);
    assert_eq!(fed_local_idle["waits"], json!([]));
    assert_eq!(fed_foreign_same_id["localSessionId"], json!(owner));
    assert_eq!(fed_foreign_same_id["hostId"], json!(remote_host_id));
    assert_eq!(fed_foreign_same_id["waits"], json!("unavailable"));
}

#[tokio::test]
async fn v7_reads_have_no_side_effects_and_projection_visits_are_constant_across_history_sizes() {
    fn measure_projection_visits(unrelated_count: usize) -> (usize, usize, usize) {
        let state = test_app_state();
        let root = state
            .test_temp_root
            .as_ref()
            .unwrap()
            .path()
            .join(format!("v7-hist-{unrelated_count}"));
        fs::create_dir_all(&root).unwrap();
        let owner = test_session_id(&state, Agent::Codex);
        let child_held = test_session_id(&state, Agent::Claude);
        let child_run = test_session_id(&state, Agent::Codex);
        let mut extra_sessions = Vec::with_capacity(unrelated_count);
        for _ in 0..unrelated_count {
            extra_sessions.push(test_session_id(&state, Agent::Codex));
        }
        let target_run_dir = root.join(".git").join("review-runs").join("target-run");
        fs::create_dir_all(&target_run_dir).unwrap();
        {
            let mut inner = state.inner.lock().unwrap();
            for (i, s) in extra_sessions.iter().enumerate() {
                inner.delegations.push(make_delegation(
                    &format!("unrelated-del-{i}"),
                    s,
                    s,
                    DelegationStatus::Completed,
                ));
                let extra_run_id = format!("unrelated-run-{i}");
                let extra_dir = root.join(".git").join("review-runs").join(&extra_run_id);
                let extra_reg = make_bound_registration(
                    &extra_run_id,
                    &format!("req-unrelated-{i}"),
                    &extra_dir,
                    s,
                    None,
                );
                inner
                    .test_run_registrations
                    .insert(extra_run_id.clone(), extra_reg);
                inner.test_runs.registered.insert(extra_run_id.clone());
                let extra_summary = TestRunSummary {
                    registration: TestRunRegistrationView::default(),
                    run_id: extra_run_id.clone(),
                    project_id: None,
                    worktree: test_run_display_path(&root),
                    run_dir: test_run_display_path(&extra_dir),
                    preset: TestRunPreset::Focused,
                    command: None,
                    command_truncated: false,
                    detached: Some(false),
                    state: TestRunState::Passed,
                    unknown_reason: None,
                    interrupted: false,
                    current_stage: None,
                    stages: Vec::new(),
                    owner_session_id: Some(s.clone()),
                    notify_to: None,
                    notify_session_id: None,
                    started_at: Some("2026-12-15T05:00:00Z".to_owned()),
                    ended_at: Some("2026-12-15T05:01:00Z".to_owned()),
                    exit_code: Some(0),
                    error: None,
                    detail_version: None,
                };
                inner.test_run_compacted.insert(
                    format!("unrelated-compacted-{i}"),
                    TestRunCompacted {
                        compacted: true,
                        request_identity: Some(format!("req-compacted-{i}")),
                        summary: extra_summary,
                        registration: None,
                        observations: Vec::new(),
                        request_stamp: TestRunFileStamp::default(),
                        results_stamp: TestRunFileStamp::default(),
                        reason: "settled".to_owned(),
                        artifact_conflict: false,
                        artifact_unavailable: false,
                    },
                );
            }
            inner.delegations.push(make_delegation(
                "target-held",
                &owner,
                &child_held,
                DelegationStatus::Running,
            ));
            inner.delegations.push(make_delegation(
                "target-run",
                &owner,
                &child_run,
                DelegationStatus::Running,
            ));
            pause_child_as_held(&mut inner, "target-held", &child_held);
            inner.delegation_waits.push(DelegationWaitRecord {
                id: "target-wait".to_owned(),
                parent_session_id: owner.clone(),
                delegation_ids: vec!["target-held".to_owned(), "target-run".to_owned()],
                mode: DelegationWaitMode::All,
                created_at: "2026-12-15T06:00:00Z".to_owned(),
                title: None,
            });
            let target_reg =
                make_bound_registration("target-run", "req-target", &target_run_dir, &owner, None);
            inner
                .test_run_registrations
                .insert("target-run".to_owned(), target_reg);
            inner.test_runs.registered.insert("target-run".to_owned());
            inner.test_run_waits.push(TestRunWaitRecord {
                id: "target-run-wait".to_owned(),
                session_id: owner.clone(),
                run_ids: vec!["target-run".to_owned()],
                mode: DelegationWaitMode::All,
                created_at: "2026-12-15T06:01:00Z".to_owned(),
                title: None,
                runs: vec![make_local_run_label(
                    "target-run",
                    &target_run_dir,
                    &root,
                    &owner,
                    Some("req-target"),
                    true,
                    false,
                )],
            });
            // Warm indexes before measuring steady-state projection.
            let _ = project_session_waits_locked(&inner, &owner);
        }

        TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.set(0));
        TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.set(0));
        TEST_TEST_RUN_INDEX_FINDS.with(|c| c.set(0));
        {
            let inner = state.inner.lock().unwrap();
            let views = project_session_waits_locked(&inner, &owner);
            assert_eq!(views.len(), 2);
            assert_eq!(views[0].attention_count, 1);
            assert_eq!(views[1].kind, SessionWaitKind::TestRuns);
        }
        let proj = TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.get());
        let lookups = TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.get());
        let run_finds = TEST_TEST_RUN_INDEX_FINDS.with(|c| c.get());
        (proj, lookups, run_finds)
    }

    let small = measure_projection_visits(1);
    let larger = measure_projection_visits(4);
    assert_eq!(
        small, larger,
        "projection, session lookup, and test-run index lookup visits must be O(wait), independent of history size"
    );
    assert!(small.0 > 0 && small.1 > 0 && small.2 > 0);

    // Multi-owner projection and publication traverse the pending wait lists once linearly
    // (1 visit per wait + 1 visit per member = 2 * owners), never O(owners * waits).
    fn measure_multi_owner_visits(owner_count: usize) -> (usize, usize) {
        let state = test_app_state();
        let mut owners = Vec::with_capacity(owner_count);
        let mut children = Vec::with_capacity(owner_count);
        for _ in 0..owner_count {
            owners.push(test_session_id(&state, Agent::Codex));
            children.push(test_session_id(&state, Agent::Claude));
        }
        {
            let mut inner = state.inner.lock().unwrap();
            for i in 0..owner_count {
                let del_id = format!("mo-del-{i}");
                inner.delegations.push(make_delegation(
                    &del_id,
                    &owners[i],
                    &children[i],
                    DelegationStatus::Running,
                ));
                inner.delegation_waits.push(DelegationWaitRecord {
                    id: format!("mo-wait-{i}"),
                    parent_session_id: owners[i].clone(),
                    delegation_ids: vec![del_id],
                    mode: DelegationWaitMode::All,
                    created_at: "2026-12-15T06:00:00Z".to_owned(),
                    title: None,
                });
            }
            TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.set(0));
            let all = project_all_session_waits_locked(&inner);
            let all_visits = TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.get());
            assert_eq!(all.len(), owner_count);

            TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.set(0));
            state.publish_session_waits_for_active_owners_locked(&inner);
            let pub_visits = TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.get());
            (all_visits, pub_visits)
        }
    }
    assert_eq!(measure_multi_owner_visits(2), (4, 4));
    assert_eq!(measure_multi_owner_visits(4), (8, 8));

    // Repeated /api/state and snapshot reads must not emit deltas, bump seq, or consume waits.
    let state = test_app_state();
    let owner = test_session_id(&state, Agent::Codex);
    let child = test_session_id(&state, Agent::Claude);
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations.push(make_delegation(
            "d-ro",
            &owner,
            &child,
            DelegationStatus::Running,
        ));
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "w-ro".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["d-ro".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
        });
        state.commit_locked(&mut inner).unwrap();
    }
    let initial_seq = state.snapshot().session_waits_seq;
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let first = get_api_state(&state).await;
    let second = get_api_state(&state).await;
    assert_eq!(first["sessionWaitsSeq"], json!(initial_seq));
    assert_eq!(second["sessionWaitsSeq"], json!(initial_seq));
    assert_eq!(first["sessionWaits"], second["sessionWaits"]);
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(state.inner.lock().unwrap().delegation_waits.len(), 1);
}

#[test]
fn v8_publication_emits_exact_one_delta_on_change_zero_on_noop_and_reloads_cleanly() {
    let state = test_app_state();
    let root = state.test_temp_root.as_ref().unwrap().path().join("v8-pub");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "Pub");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let child = create_test_project_session(&state, Agent::Claude, &project_id, &root);

    enable_native_only_demand(&state);
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let mut native_rx = state
        .state_broadcast_senders
        .native_stream_events
        .subscribe();

    // 1. Delegation wait created -> exact 1 local UI delta; positive native stream control
    //    confirms ordinary native snapshots arrive while SessionWaitsUpdated stays local-UI-only.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegations.push(make_delegation(
            "d-pub",
            &owner,
            &child,
            DelegationStatus::Running,
        ));
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "w-pub".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["d-pub".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
        });
        state.commit_locked(&mut inner).unwrap();
    }
    assert_eq!(drain_session_wait_deltas(&mut rx).len(), 1);
    let (native_total, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(
        native_total > 0,
        "positive control: ordinary native snapshot must reach nativeOnly=1 stream"
    );
    assert!(native_wait_deltas.is_empty());

    // 2. Unchanged commit -> 0 deltas, seq unchanged.
    let seq_before_noop = state.snapshot().session_waits_seq;
    {
        let mut inner = state.inner.lock().unwrap();
        state.commit_locked(&mut inner).unwrap();
    }
    assert_eq!(drain_session_wait_deltas(&mut rx).len(), 0);
    let (native_total, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_total > 0);
    assert!(native_wait_deltas.is_empty());
    assert_eq!(state.snapshot().session_waits_seq, seq_before_noop);

    // 3. Live hold change -> exact 1 local UI delta, 0 SessionWaitsUpdated on nativeOnly=1 stream.
    {
        let mut inner = state.inner.lock().unwrap();
        pause_child_as_held(&mut inner, "d-pub", &child);
        state.commit_locked(&mut inner).unwrap();
    }
    assert_eq!(drain_session_wait_deltas(&mut rx).len(), 1);
    let (native_total, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_total > 0);
    assert!(native_wait_deltas.is_empty());

    // 4. Delegation wait consumed -> exact 1 local UI delta with waits=[], 0 SessionWaitsUpdated on nativeOnly=1 stream.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delegation_waits.clear();
        state.commit_locked(&mut inner).unwrap();
    }
    let cleared = drain_session_wait_deltas(&mut rx);
    assert_eq!(cleared.len(), 1);
    let (native_total, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_total > 0);
    assert!(native_wait_deltas.is_empty());
    match &cleared[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id, waits, ..
        } => {
            assert_eq!(session_id, &owner);
            assert!(waits.is_empty());
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }

    // 5. SQLite reload does not resurrect consumed wait.
    let reloaded = load_state(state.persistence_path.as_path())
        .unwrap()
        .expect("persisted state should exist");
    assert!(reloaded.delegation_waits.is_empty());
    assert!(
        reloaded
            .published_session_waits
            .lock()
            .unwrap()
            .by_session
            .is_empty()
    );
}

#[test]
fn v8_unclassified_ack_writer_publishes_refused_by_host_and_rolls_back_on_persist_failure() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v8-unclassified");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "UnclassifiedAck");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let run_id = "test-unclassified-wait";
    let run_dir = root.join(".git").join("review-runs").join(run_id);
    fs::create_dir_all(&run_dir).unwrap();

    let commit = "a".repeat(40);
    let tree = "b".repeat(40);
    let source = json!({"commit": commit, "tree": tree, "submodules": [], "changes": []});
    let started = "2026-12-15T06:00:01.000Z";
    let ended = "2026-12-15T06:01:00.000Z";
    let request = json!({
        "root": root.to_string_lossy(),
        "full": false,
        "input": "commit",
        "sourceId": source,
        "stages": [{
            "name": "focused",
            "kind": "other",
            "command": "pwsh",
            "args": ["-NoProfile", "-File", "scripts/wrapper.ps1"]
        }],
        "started": started,
    });
    let results = json!({
        "sourceIdBefore": source,
        "sourceIdAfter": source,
        "state": "passed",
        "exitCode": 0,
        "started": started,
        "ended": ended,
        "stages": [{
            "name": "focused",
            "state": "passed",
            "code": 0,
            "started": "2026-12-15T06:00:10.000Z",
            "ended": "2026-12-15T06:00:50.000Z",
            "command": ["pwsh", "-NoProfile", "-File", "scripts/wrapper.ps1"],
            "tests": {"passed": 1, "failed": 0}
        }],
        "input": {
            "kind": "commit",
            "commit": commit,
            "cleanBefore": true,
            "after": {"commit": commit, "clean": true, "paths": []},
            "outcome": "clean",
            "eligible": true
        }
    });
    fs::write(
        run_dir.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    fs::write(
        run_dir.join("results.json"),
        serde_json::to_vec(&results).unwrap(),
    )
    .unwrap();

    let TestRunJson::Parsed(parsed_request, _, _) =
        test_run_read_json(&run_dir.join("request.json"))
    else {
        panic!("expected valid request.json");
    };
    let request_identity = test_run_registration_identity(&parsed_request)
        .ok()
        .expect("request identity should parse");
    let mut reg = make_bound_registration(run_id, &request_identity, &run_dir, &owner, None);
    reg.worktree = test_run_display_path(&root);
    reg.registered_at = "2026-12-15T06:00:00.000Z".to_owned();
    reg.started_at = Some(started.to_owned());

    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert(run_id.to_owned(), reg.clone());
        inner.test_runs.registered.insert(run_id.to_owned());
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-unclassified".to_owned(),
            session_id: owner.clone(),
            run_ids: vec![run_id.to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00.000Z".to_owned(),
            title: Some("Unclassified check".to_owned()),
            runs: vec![make_local_run_label(
                run_id,
                &run_dir,
                &root,
                &owner,
                Some(&request_identity),
                true,
                true,
            )],
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let before_snap = state.snapshot();
    assert_eq!(
        before_snap.session_waits[&owner][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );
    assert_eq!(
        before_snap.session_waits[&owner][0].members[0].awaiting_record,
        Some(true)
    );

    enable_native_only_demand(&state);
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let mut native_rx = state
        .state_broadcast_senders
        .native_stream_events
        .subscribe();

    // Persist failure rolls back verification_record and leaves published wait views & seq unchanged.
    let saved_path = state.persistence_path.clone();
    let blocked_dir = root.join("blocked-persistence-dir");
    fs::create_dir(&blocked_dir).unwrap();
    state.persistence_path = Arc::new(blocked_dir);
    assert!(!state.reject_unclassified_verification_record(&reg, &["focused".to_owned()]));
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    let (_, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_wait_deltas.is_empty());
    let rollback_snap = state.snapshot();
    assert_eq!(
        rollback_snap.session_waits_seq,
        before_snap.session_waits_seq
    );
    assert_eq!(rollback_snap.revision, before_snap.revision);
    assert_eq!(
        rollback_snap.session_waits[&owner][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );
    assert_eq!(
        rollback_snap.session_waits[&owner][0].members[0].awaiting_record,
        Some(true)
    );

    // Restoring persistence succeeds: emits exact 1 local UI delta (0 on nativeOnly=1),
    // advances session_waits_seq at unchanged revision, publishes RefusedByHost, and keeps
    // awaitingRecord=true consistent with ResumedAwaitingEvidence until refresh consumes the wait.
    state.persistence_path = saved_path;
    assert!(state.reject_unclassified_verification_record(&reg, &["focused".to_owned()]));
    let deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas.len(), 1);
    let (_, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_wait_deltas.is_empty());
    let after_snap = state.snapshot();
    assert_eq!(after_snap.revision, before_snap.revision);
    assert_eq!(
        after_snap.session_waits_seq,
        before_snap.session_waits_seq + 1
    );
    assert_eq!(
        after_snap.session_waits[&owner][0].registration,
        SessionWaitRegistrationState::ResumedAwaitingEvidence
    );
    assert_eq!(
        after_snap.session_waits[&owner][0].delivery,
        SessionWaitDeliveryState::ResumeQueuedStartUnknown
    );
    assert_eq!(
        after_snap.session_waits[&owner][0].members[0].evidence,
        Some(SessionWaitRunEvidence::RefusedByHost)
    );
    assert_eq!(
        after_snap.session_waits[&owner][0].members[0].awaiting_record,
        Some(true)
    );

    // Follow-up refresh consumes the final wait and clears published session waits cleanly.
    let _ = state.refresh_test_run_waits();
    assert!(!state.snapshot().session_waits.contains_key(&owner));
    let cleared = drain_session_wait_deltas(&mut rx);
    assert_eq!(cleared.len(), 1);
    match &cleared[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id, waits, ..
        } => {
            assert_eq!(session_id, &owner);
            assert!(waits.is_empty());
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }
}

#[tokio::test]
async fn v8_failed_ack_persist_and_sse_cut_request_stay_isolated_and_binding_retry_publishes() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    enable_native_only_demand(&state);
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v8-cut-and-retry");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "CutAndRetry");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let run_dir = root.join(".git").join("review-runs").join("run-cut");
    fs::create_dir_all(&run_dir).unwrap();
    let reg = make_bound_registration("run-cut", "req-cut", &run_dir, &owner, None);

    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert("run-cut".to_owned(), reg.clone());
        inner.test_runs.registered.insert("run-cut".to_owned());
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-cut".to_owned(),
            session_id: owner.clone(),
            run_ids: vec!["run-cut".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-cut",
                &run_dir,
                &root,
                &owner,
                Some("req-cut"),
                true,
                true,
            )],
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let before_snap = state.snapshot();
    assert_eq!(
        before_snap.session_waits[&owner][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let mut native_rx = state
        .state_broadcast_senders
        .native_stream_events
        .subscribe();

    // 1. Failed settle.rs ACK persist leaves published table & seq unchanged.
    let saved_path = state.persistence_path.clone();
    let blocked_dir = root.join("blocked-cut-persist");
    fs::create_dir(&blocked_dir).unwrap();
    state.persistence_path = Arc::new(blocked_dir);
    state.note_engram_verification_record_ack(
        &reg,
        TestRunVerificationAck::Rejected {
            detail: "claim expired".to_owned(),
            producer_body_digest: None,
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits_seq,
        before_snap.session_waits_seq
    );
    assert_eq!(
        state.snapshot().session_waits[&owner][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    // 2. Read-only POST /api/events/full-state cut request serves the published table without
    //    advancing session_waits_seq or exposing the unpersisted ACK.
    let app = app_router(state.clone());
    let cut_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/events/full-state")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cut_resp.status(), StatusCode::NO_CONTENT);
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits_seq,
        before_snap.session_waits_seq
    );
    assert_eq!(
        state.snapshot().session_waits[&owner][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    // 3. Even a subsequent non-commit projection keeps the failed ACK out until persisted.
    {
        let inner = state.inner.lock().unwrap();
        state.publish_session_waits_for_sessions_locked(&inner, std::iter::once(owner.clone()));
    }
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits_seq,
        before_snap.session_waits_seq
    );

    // 4. Once storage recovers and a commit persists the row, the ACK publishes cleanly.
    state.persistence_path = saved_path;
    {
        let mut inner = state.inner.lock().unwrap();
        state.commit_locked(&mut inner).unwrap();
    }
    assert_eq!(drain_session_wait_deltas(&mut rx).len(), 1);
    let (native_total, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_total > 0);
    assert!(native_wait_deltas.is_empty());
    assert_eq!(
        state.snapshot().session_waits[&owner][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Rejected)
    );

    // 5. BindingRetry writer (`binding_retry.rs` restore_verification_binding_wait) publishes
    //    evidence Pending at unchanged global revision when persisted (0 on nativeOnly=1).
    let retry_dir = root.join(".git").join("review-runs").join("run-retry");
    fs::create_dir_all(&retry_dir).unwrap();
    let reg_initial = make_bound_registration("run-retry", "req-retry", &retry_dir, &owner, None);
    let mut reg_retry = reg_initial.clone();
    reg_retry.verification_record = Some(TestRunVerificationAck::BindingRetry {
        wait: None,
        body_digest: "digest-retry".to_owned(),
    });
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert("run-retry".to_owned(), reg_initial.clone());
        inner.test_runs.registered.insert("run-retry".to_owned());
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-retry".to_owned(),
            session_id: owner.clone(),
            run_ids: vec!["run-retry".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:01:00Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-retry",
                &retry_dir,
                &root,
                &owner,
                Some("req-retry"),
                true,
                true,
            )],
        });
        state.commit_locked(&mut inner).unwrap();
    }
    let _ = drain_session_wait_deltas(&mut rx);
    let _ = drain_native_events(&mut native_rx);
    let rev_before_retry = state.snapshot().revision;
    let seq_before_retry = state.snapshot().session_waits_seq;
    state.restore_verification_binding_wait(&reg_retry, &reg_initial, state.engram_budget_clock());
    let retry_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(retry_deltas.len(), 1);
    let (_, native_wait_deltas) = drain_native_events(&mut native_rx);
    assert!(native_wait_deltas.is_empty());
    let after_retry = state.snapshot();
    assert_eq!(after_retry.revision, rev_before_retry);
    assert_eq!(after_retry.session_waits_seq, seq_before_retry + 1);
    let retry_view = after_retry.session_waits[&owner]
        .iter()
        .find(|w| w.wait_id == "w-retry")
        .unwrap();
    assert_eq!(
        retry_view.members[0].evidence,
        Some(SessionWaitRunEvidence::Pending)
    );
}

#[test]
fn v8_followup_reservation_insert_and_release_publish_while_all_mode_wait_stays_pending() {
    let state = test_app_state();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v8-followup-res");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "FollowupRes");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let child_done = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let child_run = create_test_project_session(&state, Agent::Claude, &project_id, &root);

    {
        let mut inner = state.inner.lock().unwrap();
        let mut del_done = make_delegation(
            "del-res-done",
            &owner,
            &child_done,
            DelegationStatus::Completed,
        );
        del_done.mode = DelegationMode::Worker;
        del_done.cwd = root.to_string_lossy().into_owned();
        let mut del_run =
            make_delegation("del-res-run", &owner, &child_run, DelegationStatus::Running);
        del_run.mode = DelegationMode::Worker;
        del_run.cwd = root.to_string_lossy().into_owned();
        inner.delegations.push(del_done);
        inner.delegations.push(del_run);
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "w-all-res".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["del-res-done".to_owned(), "del-res-run".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
        });
        state.commit_locked(&mut inner).unwrap();
    }

    assert_eq!(state.snapshot().session_waits[&owner][0].satisfied_count, 1);
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();

    // Running followup_delegation on a child with no live runtime executes Phase 1
    // (reservation insert -> publishes satisfied_count=0 while wait stays pending) and then
    // drops the admission guard (release_delegation_followup_reservation -> publishes
    // satisfied_count=1 while wait stays pending).
    let _ = state.followup_delegation(&owner, "del-res-done", "Check follow-up".to_owned());
    let deltas = drain_session_wait_deltas(&mut rx);
    let counts: Vec<usize> = deltas
        .iter()
        .map(|event| match event {
            DeltaEvent::SessionWaitsUpdated { waits, .. } => {
                assert_eq!(waits.len(), 1);
                waits[0].satisfied_count
            }
            _ => panic!("expected SessionWaitsUpdated"),
        })
        .collect();
    assert_eq!(
        counts,
        vec![0, 1],
        "reservation insert must publish 1->0 and release must publish 0->1 while all-mode wait stays pending"
    );
    assert_eq!(state.snapshot().session_waits[&owner][0].satisfied_count, 1);
}

#[test]
fn m2_remote_member_currency_and_federation_durability_restore_publication() {
    let state = test_app_state();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("m2-remote-currency");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "RemoteCurrency");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let other_owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);

    let local_id = {
        let mut inner = state.inner.lock().unwrap();
        prepare_federation_boot(&mut inner, state.persistence_path.as_path(), &mut None).unwrap();
        inner.federation.local.clone().expect("local federation id")
    };
    state
        .configure_federation(FederationSettings {
            enabled: true,
            role: FederationRole::Central,
            central: Some(local_id.clone()),
        })
        .unwrap();

    let remote_host = FederationHostIdentity {
        host_id: "932a546b-4ab2-49a7-a5cb-499cbfac2eab".to_owned(),
        host_generation: 2,
    };
    let remote_identity = RemoteTestRunIdentity {
        origin: TestRunNativeOrigin {
            host: remote_host.clone(),
            native_session_id: "session-remote-m2".to_owned(),
            native_creation_id: "creation-remote-m2".to_owned(),
            project_id: project_id.clone(),
            project_scope: Some("github.com/grlap/TermAl".to_owned()),
            causal_request: None,
        },
        run_id: "run-remote-m2".to_owned(),
        request_identity: "req-remote-m2".to_owned(),
        locator_identity: "loc-remote-m2".to_owned(),
        started_at: Some("2026-12-15T06:00:01Z".to_owned()),
    };
    let remote_completion: native_test_completion::Completion = serde_json::from_value(json!({
        "schema_version": 1,
        "origin": {
            "host_id": "932a546b-4ab2-49a7-a5cb-499cbfac2eab",
            "runner_session_id": "session-remote-m2"
        },
        "run_id": "run-remote-m2",
        "mode": "full",
        "result": {
            "verdict": "PASS",
            "terminal": true,
            "exit": 0,
            "reason": ""
        },
        "input": {},
        "finished_at": "2026-12-15T06:05:00Z"
    }))
    .unwrap();

    let local_run_dir = root.join(".git").join("review-runs").join("run-local-hold");
    fs::create_dir_all(&local_run_dir).unwrap();
    let local_reg = make_bound_registration(
        "run-local-hold",
        "req-local-hold",
        &local_run_dir,
        &owner,
        None,
    );
    let other_run_dir = root
        .join(".git")
        .join("review-runs")
        .join("run-other-local");
    fs::create_dir_all(&other_run_dir).unwrap();
    let other_reg = make_bound_registration(
        "run-other-local",
        "req-other-local",
        &other_run_dir,
        &other_owner,
        None,
    );

    {
        let mut inner = state.inner.lock().unwrap();
        let peer_record: FederationPeerRecord = serde_json::from_value(json!({
            "identity": {
                "hostId": remote_host.host_id,
                "hostGeneration": remote_host.host_generation
            },
            "enrollmentGeneration": 1,
            "recordGeneration": 1,
            "transportGeneration": 1,
            "displayName": "WinB",
            "platform": "windows",
            "arch": "x86_64",
            "endpoint": {
                "sshHost": "winb.example",
                "sshUser": "tester",
                "sshPort": 22,
                "knownHostsRef": "known-hosts-winb",
                "hostKeyRef": "host-key-winb",
                "satelliteFederationPort": 18787,
                "centralFederationPort": 18788,
                "satelliteReverseForwardPort": 18789
            },
            "pairCapabilityRef": "cap-ref-winb",
            "profile": {
                "protocolVersion": 1,
                "schemaVersion": "1",
                "binarySha256": "0".repeat(64),
                "toolchainIdentity": "rustc-test"
            },
            "capacity": {
                "maxSessions": 4,
                "buildSlots": 1,
                "gateSlots": 1
            },
            "membership": "active",
            "verification": null
        }))
        .unwrap();
        inner
            .federation
            .peers
            .insert(remote_host.host_id.clone(), peer_record);
        inner.federation.version += 1;
        let project = inner
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .unwrap();
        project.engram = Some(
            serde_json::from_value(json!({
                "authorityStoreKey": {
                    "databasePath": "fixture-store.db",
                    "projectId": "github.com/grlap/TermAl"
                }
            }))
            .unwrap(),
        );
        let owner_creation_id = inner.sessions[inner.find_session_index(&owner).unwrap()]
            .federation_native_creation_id
            .clone();

        inner
            .test_run_registrations
            .insert("run-local-hold".to_owned(), local_reg);
        inner
            .test_runs
            .registered
            .insert("run-local-hold".to_owned());
        inner
            .test_run_registrations
            .insert("run-other-local".to_owned(), other_reg);
        inner
            .test_runs
            .registered
            .insert("run-other-local".to_owned());

        let mut remote_label =
            make_local_run_label("run-remote-m2", &root, &root, &owner, None, false, false);
        remote_label.remote = Some(RemoteTestRunWaitLabel {
            host: remote_host.clone(),
            project_id: project_id.clone(),
            creation_id: owner_creation_id,
            project_scope: Some("github.com/grlap/TermAl".to_owned()),
            identity: Some(remote_identity.clone()),
            facts: Some(RemoteTestRunFacts {
                identity: remote_identity,
                completion: Some(remote_completion),
                conflict: None,
                identity_conflict: false,
            }),
            detail: "passed".to_owned(),
            confirmed: true,
        });

        // Mixed wait: confirmed remote Pass + local pending run so the all-mode wait stays pending.
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-m2-mixed".to_owned(),
            session_id: owner.clone(),
            run_ids: vec!["run-remote-m2".to_owned(), "run-local-hold".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: Some("Mixed remote wait".to_owned()),
            runs: vec![
                remote_label,
                make_local_run_label(
                    "run-local-hold",
                    &local_run_dir,
                    &root,
                    &owner,
                    Some("req-local-hold"),
                    true,
                    false,
                ),
            ],
        });
        // Local-only wait on another owner (must not be published on federation durability restore).
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-m2-local-only".to_owned(),
            session_id: other_owner.clone(),
            run_ids: vec!["run-other-local".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-other-local",
                &other_run_dir,
                &root,
                &other_owner,
                Some("req-other-local"),
                true,
                false,
            )],
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let initial_remote = &state.snapshot().session_waits[&owner][0].members[0];
    assert_eq!(
        initial_remote.condition,
        SessionWaitMemberCondition::Satisfied
    );
    assert_eq!(initial_remote.reason, "passed");
    assert_eq!(initial_remote.verdict, Some(SessionWaitRunVerdict::Pass));

    // T1: drop federation durability (no publication on drop), publish for owner for an
    // unrelated reason (records observationUnavailable without verdict), then restore
    // durability through the production path -> exactly 1 publication restoring Pass.
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    {
        let mut inner = state.inner.lock().unwrap();
        inner.set_federation_durable(false, "mutation_install");
    }
    assert!(
        drain_session_wait_deltas(&mut rx).is_empty(),
        "dropping federation durability must not publish"
    );
    {
        let inner = state.inner.lock().unwrap();
        state.publish_session_waits_for_sessions_locked(&inner, [owner.clone()]);
    }
    let window_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(window_deltas.len(), 1);
    let in_window = &state.snapshot().session_waits[&owner][0].members[0];
    assert_eq!(in_window.condition, SessionWaitMemberCondition::Unknown);
    assert_eq!(in_window.reason, "observationUnavailable");
    assert_eq!(in_window.verdict, Some(SessionWaitRunVerdict::None));
    assert_eq!(in_window.evidence, None);

    state.reconcile_federation_durability().unwrap();
    let restore_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(
        restore_deltas.len(),
        1,
        "T1: durability restoration must publish once for the remote-member owner"
    );
    assert!(matches!(
        &restore_deltas[0],
        DeltaEvent::SessionWaitsUpdated { session_id, .. } if session_id == &owner
    ));
    let restored = &state.snapshot().session_waits[&owner][0].members[0];
    assert_eq!(restored.condition, SessionWaitMemberCondition::Satisfied);
    assert_eq!(restored.reason, "passed");
    assert_eq!(restored.verdict, Some(SessionWaitRunVerdict::Pass));
    assert_eq!(restored.evidence, None);

    // T3: durability is already true and the finishing site is reached again for the same
    // image -> 0 publications, 0 projection visits, session_waits_seq unchanged.
    let seq_before_t3 = state.snapshot().session_waits_seq;
    TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.set(0));
    state.reconcile_federation_durability().unwrap();
    assert!(
        drain_session_wait_deltas(&mut rx).is_empty(),
        "T3: already-durable finish must publish nothing"
    );
    assert_eq!(
        TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.get()),
        0,
        "T3: already-durable finish must perform zero projection visits"
    );
    assert_eq!(state.snapshot().session_waits_seq, seq_before_t3);

    // T2: disable federation while keeping Central role via the production mutation ->
    // exactly 1 publication showing unknown / observationUnavailable / verdict none.
    state
        .configure_federation(FederationSettings {
            enabled: false,
            role: FederationRole::Central,
            central: Some(local_id.clone()),
        })
        .unwrap();
    let disable_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(
        disable_deltas.len(),
        1,
        "T2: disabling federation must publish once for the remote-member owner"
    );
    assert!(matches!(
        &disable_deltas[0],
        DeltaEvent::SessionWaitsUpdated { session_id, .. } if session_id == &owner
    ));
    let disabled = &state.snapshot().session_waits[&owner][0].members[0];
    assert_eq!(disabled.condition, SessionWaitMemberCondition::Unknown);
    assert_eq!(disabled.reason, "observationUnavailable");
    assert_eq!(disabled.verdict, Some(SessionWaitRunVerdict::None));
    assert_eq!(disabled.evidence, None);

    // Re-enabling federation via production mutation restores Pass in 1 publication.
    state
        .configure_federation(FederationSettings {
            enabled: true,
            role: FederationRole::Central,
            central: Some(local_id),
        })
        .unwrap();
    let reenable_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(reenable_deltas.len(), 1);
    let reenabled = &state.snapshot().session_waits[&owner][0].members[0];
    assert_eq!(reenabled.condition, SessionWaitMemberCondition::Satisfied);
    assert_eq!(reenabled.verdict, Some(SessionWaitRunVerdict::Pass));

    // Durability restoration with no remote-member wait publishes nothing, keeps
    // session_waits_seq unchanged, and performs zero projection visits.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.test_run_waits.retain(|wait| wait.id != "w-m2-mixed");
        state.commit_locked(&mut inner).unwrap();
    }
    let _ = drain_session_wait_deltas(&mut rx);
    {
        let mut inner = state.inner.lock().unwrap();
        inner.set_federation_durable(false, "mutation_install");
    }
    let seq_before_empty = state.snapshot().session_waits_seq;
    TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.set(0));
    state.reconcile_federation_durability().unwrap();
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.get()), 0);
    assert_eq!(state.snapshot().session_waits_seq, seq_before_empty);
}

#[tokio::test]
async fn v11_failed_observation_interruption_preserves_tracking_event_without_publishing_wait_change()
 {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v11-failed-interrupt");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "FailedInterrupt");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let (runtime, _commands) = test_codex_runtime_handle("failed-interrupt-runtime");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
    }

    let start_obs = |key: &str| -> String {
        state.note_engram_command_started(
            &owner,
            &EngramObservationProvenance::Ambient,
            key,
            Some("cargo test"),
            Some(&test_run_display_path(&root)),
        );
        state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
            .unwrap()
            .execution_id
            .clone()
    };
    let obs_a = start_obs("obs-a");
    let obs_b = start_obs("obs-b");

    let wait_resp = state
        .create_test_run_wait(
            &owner,
            serde_json::from_value(json!({"runIds": [&obs_a, &obs_b], "mode": "all"})).unwrap(),
        )
        .unwrap();
    assert!(!wait_resp.resume_prompt_queued);

    let before_snap = state.snapshot();
    let before_wait = &before_snap.session_waits[&owner][0];
    assert_eq!(before_wait.members.len(), 2);
    assert_eq!(
        before_wait.members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(before_wait.members[0].reason, "running");
    assert_eq!(
        before_wait.members[0].verdict,
        Some(SessionWaitRunVerdict::None)
    );

    let started_at = state.inner.lock().unwrap().test_run_observations[&obs_a]
        .summary
        .started_at
        .clone()
        .unwrap();

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let saved_path = state.persistence_path.clone();
    // Point persistence at a directory so synchronous SQLite persistence fails.
    state.persistence_path = Arc::new(root.clone());
    let err = state
        .interrupt_test_run_monitoring(
            &obs_a,
            InterruptTestRunMonitoringRequest {
                owner_session_id: owner.clone(),
                started_at,
                reason: "Lost terminal observation".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .observations_failed
            .contains(&obs_a)
    );

    let mut saw_obs_a_tracking_failure = false;
    let mut wait_deltas = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event) = serde_json::from_str::<DeltaEvent>(&payload) {
            match event {
                DeltaEvent::TestRunChanged { ref run, .. } if run.run_id == obs_a => {
                    saw_obs_a_tracking_failure = true;
                }
                DeltaEvent::TestRunsInvalidated {
                    internal: Some(ref original),
                    ..
                } if matches!(
                    original.as_ref(),
                    DeltaEvent::TestRunChanged { run, .. } if run.run_id == obs_a
                ) =>
                {
                    saw_obs_a_tracking_failure = true;
                }
                DeltaEvent::SessionWaitsUpdated { .. } => wait_deltas.push(event),
                _ => {}
            }
        }
    }
    assert!(
        saw_obs_a_tracking_failure,
        "failed observation write must preserve obs_a's tracking-failure delta"
    );
    assert!(
        wait_deltas.is_empty(),
        "failed observation write must not emit SessionWaitsUpdated"
    );

    // Neither UI snapshot nor session inventory may adopt the failed-write disposition.
    let failed_snap = state.snapshot();
    assert_eq!(failed_snap.session_waits_seq, before_snap.session_waits_seq);
    let snap_member_a = &failed_snap.session_waits[&owner][0].members[0];
    assert_eq!(
        snap_member_a.condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(snap_member_a.reason, "running");
    assert_eq!(snap_member_a.verdict, Some(SessionWaitRunVerdict::None));

    let api_state = get_api_state(&state).await;
    let rows = mailbox_peer_session_listing(&api_state, false);
    let owner_row = rows.iter().find(|row| row["sessionId"] == owner).unwrap();
    assert_eq!(
        owner_row["waits"][0]["members"][0]["condition"],
        "outstanding"
    );
    assert_eq!(owner_row["waits"][0]["members"][0]["reason"], "running");
    assert_eq!(owner_row["waits"][0]["members"][0]["verdict"], "none");

    // Restoring persistence and updating sibling obs_b updates obs_b while still
    // keeping failed-write obs_a on its last accepted transition.
    state.persistence_path = saved_path;
    state.note_engram_command_finished(
        &owner,
        &EngramObservationProvenance::Ambient,
        "obs-b",
        "cargo test",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
        Some(EngramCommandExit::Code(0)),
    );
    let sibling_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(sibling_deltas.len(), 1);
    let after_sibling = state.snapshot();
    let sibling_wait = &after_sibling.session_waits[&owner][0];
    assert_eq!(
        sibling_wait.members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(sibling_wait.members[0].reason, "running");
    assert_eq!(
        sibling_wait.members[1].condition,
        SessionWaitMemberCondition::Satisfied
    );
    assert_eq!(sibling_wait.members[1].reason, "passed");

    // Once obs_a's observation transition is accepted by persistence, the wait
    // publishes Unknown / interrupted and advances session_waits_seq.
    let seq_before_accept = after_sibling.session_waits_seq;
    {
        let mut inner = state.inner.lock().unwrap();
        let accepted = inner.test_run_observations[&obs_a].clone();
        state.persist_test_command_observation_locked(&mut inner, accepted);
    }
    assert!(
        !state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .observations_failed
            .contains(&obs_a)
    );
    let accepted_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(accepted_deltas.len(), 1);
    let final_snap = state.snapshot();
    assert_eq!(final_snap.session_waits_seq, seq_before_accept + 1);
    let final_member_a = &final_snap.session_waits[&owner][0].members[0];
    assert_eq!(
        final_member_a.condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(final_member_a.reason, "interrupted");
    assert_eq!(final_member_a.verdict, Some(SessionWaitRunVerdict::Unknown));
}

#[tokio::test]
async fn v12_background_observation_fence_holds_wait_through_pending_and_failed_and_releases_on_ack()
 {
    let mut state = test_app_state();
    let (persist_tx, persist_rx) = mpsc::channel();
    state.persist_tx = persist_tx;
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v12-bg-observation-fence");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "BgObservationFence");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let (runtime, _commands) = test_codex_runtime_handle("bg-obs-fence-runtime");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
    }

    let recv_obs_fence = |target_id: &str| loop {
        let request = persist_rx
            .try_recv()
            .expect("expected queued observation persistence fence");
        if let PersistRequest::Fence(fence) = request
            && matches!(
                &fence.target,
                PersistFenceTarget::TestRunObservation(obs) if obs.execution_id == target_id
            )
        {
            break fence;
        }
    };

    let start_durable_obs = |key: &str| -> String {
        state.note_engram_command_started(
            &owner,
            &EngramObservationProvenance::Ambient,
            key,
            Some("cargo test"),
            Some(&test_run_display_path(&root)),
        );
        let id = state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
            .unwrap()
            .execution_id
            .clone();
        let fence = recv_obs_fence(&id);
        fence.finish(Ok(()));
        state.step_test_command_observation_persistence();
        assert!(
            state
                .inner
                .lock()
                .unwrap()
                .test_runs
                .observations_durable
                .contains(&id)
        );
        id
    };
    let obs_a = start_durable_obs("bg-obs-a");
    let obs_b = start_durable_obs("bg-obs-b");

    let wait_resp = state
        .create_test_run_wait(
            &owner,
            serde_json::from_value(json!({"runIds": [&obs_a, &obs_b], "mode": "all"})).unwrap(),
        )
        .unwrap();
    assert!(!wait_resp.resume_prompt_queued);
    while persist_rx.try_recv().is_ok() {}

    let before_snap = state.snapshot();
    assert_eq!(
        before_snap.session_waits[&owner][0].members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();

    // 1. Queue a background-persisted interruption of obs_a. While its fence is
    //    still pending, TestRunChanged/TestRunsInvalidated is emitted for obs_a
    //    but sessionWaits and inventory keep Outstanding / running.
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_a, |row| {
                row.summary.state = TestRunState::Unknown;
                row.summary.interrupted = true;
                row.monitoring_interrupted_at = Some(test_run_timestamp());
                row.summary.error = Some("Operator stopped monitoring".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
    }
    let failed_fence = recv_obs_fence(&obs_a);

    let mut saw_pending_invalidation = false;
    let mut pending_wait_deltas = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event) = serde_json::from_str::<DeltaEvent>(&payload) {
            match event {
                DeltaEvent::TestRunChanged { ref run, .. } if run.run_id == obs_a => {
                    saw_pending_invalidation = true;
                }
                DeltaEvent::TestRunsInvalidated {
                    internal: Some(ref original),
                    ..
                } if matches!(
                    original.as_ref(),
                    DeltaEvent::TestRunChanged { run, .. } if run.run_id == obs_a
                ) =>
                {
                    saw_pending_invalidation = true;
                }
                DeltaEvent::SessionWaitsUpdated { .. } => pending_wait_deltas.push(event),
                _ => {}
            }
        }
    }
    assert!(saw_pending_invalidation);
    assert!(
        pending_wait_deltas.is_empty(),
        "pending background observation fence must not publish wait change before confirmation"
    );
    assert_eq!(
        state.snapshot().session_waits_seq,
        before_snap.session_waits_seq
    );
    assert_eq!(
        state.snapshot().session_waits[&owner][0].members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(
        state.snapshot().session_waits[&owner][0].members[0].reason,
        "running"
    );

    // 2. The background SQLite write fails -> fence settles Err(WriteFailed).
    //    Tracking-failure delta is preserved, sessionWaits stays Outstanding / running.
    failed_fence.finish(Err(PersistFenceError::WriteFailed("disk full".to_owned())));
    state.step_test_command_observation_persistence();
    assert!(
        state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .observations_failed
            .contains(&obs_a)
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits_seq,
        before_snap.session_waits_seq
    );
    let api_state = get_api_state(&state).await;
    let rows = mailbox_peer_session_listing(&api_state, false);
    let owner_row = rows.iter().find(|row| row["sessionId"] == owner).unwrap();
    assert_eq!(
        owner_row["waits"][0]["members"][0]["condition"],
        "outstanding"
    );
    assert_eq!(owner_row["waits"][0]["members"][0]["reason"], "running");

    // Sibling obs_b finishes and confirms durably while obs_a is still failed:
    // obs_b becomes Satisfied / passed while obs_a stays Outstanding / running.
    state.note_engram_command_finished(
        &owner,
        &EngramObservationProvenance::Ambient,
        "bg-obs-b",
        "cargo test",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
        Some(EngramCommandExit::Code(0)),
    );
    let sibling_fence = recv_obs_fence(&obs_b);
    sibling_fence.finish(Ok(()));
    state.step_test_command_observation_persistence();
    let sibling_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(sibling_deltas.len(), 1);
    let after_sibling = state.snapshot();
    assert_eq!(
        after_sibling.session_waits[&owner][0].members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(
        after_sibling.session_waits[&owner][0].members[1].condition,
        SessionWaitMemberCondition::Satisfied
    );

    // 3. Retry write succeeds via its background fence -> releases publication
    //    of Unknown / interrupted and advances session_waits_seq.
    let seq_before_ack = after_sibling.session_waits_seq;
    {
        let mut inner = state.inner.lock().unwrap();
        let accepted = inner.test_run_observations[&obs_a].clone();
        state.persist_test_command_observation_locked(&mut inner, accepted);
    }
    let accepted_fence = recv_obs_fence(&obs_a);
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    accepted_fence.finish(Ok(()));
    state.step_test_command_observation_persistence();
    assert!(
        state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .observations_durable
            .contains(&obs_a)
    );
    let ack_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(ack_deltas.len(), 1);
    let final_snap = state.snapshot();
    assert_eq!(final_snap.session_waits_seq, seq_before_ack + 1);
    let final_a = &final_snap.session_waits[&owner][0].members[0];
    assert_eq!(final_a.condition, SessionWaitMemberCondition::Unknown);
    assert_eq!(final_a.reason, "interrupted");
    assert_eq!(final_a.verdict, Some(SessionWaitRunVerdict::Unknown));
}

#[test]
fn v13_failed_terminal_ack_write_does_not_supply_verdict_on_sibling_reprojection() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v13-failed-terminal-ack-verdict");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "FailedTerminalAck");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let run_dir = root
        .join(".git")
        .join("review-runs")
        .join("run-ack-verdict");
    fs::create_dir_all(&run_dir).unwrap();
    let reg = make_bound_registration("run-ack-verdict", "req-ack-verdict", &run_dir, &owner, None);

    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert("run-ack-verdict".to_owned(), reg.clone());
        inner
            .test_runs
            .registered
            .insert("run-ack-verdict".to_owned());
        let mut label = make_local_run_label(
            "run-ack-verdict",
            &run_dir,
            &root,
            &owner,
            Some("req-ack-verdict"),
            true,
            false,
        );
        label.registration_progress.indexed = false;
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-ack-verdict".to_owned(),
            session_id: owner.clone(),
            run_ids: vec!["run-ack-verdict".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
            runs: vec![label],
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let before_snap = state.snapshot();
    let before_wait = &before_snap.session_waits[&owner][0];
    assert_eq!(before_wait.satisfied_count, 0);
    assert_eq!(
        before_wait.members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(before_wait.members[0].reason, "running");
    assert_eq!(
        before_wait.members[0].verdict,
        Some(SessionWaitRunVerdict::None)
    );
    assert_eq!(
        before_wait.members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let saved_path = state.persistence_path.clone();
    let blocked_dir = root.join("blocked-terminal-ack-persist");
    fs::create_dir(&blocked_dir).unwrap();
    state.persistence_path = Arc::new(blocked_dir);

    let settled_pass_ack = TestRunVerificationAck::Settled {
        receipt: EngramVerificationRecordReceipt {
            operation: "op-ack-verdict".to_owned(),
            producer: "engram".to_owned(),
            verifications: vec![EngramVerificationRecordVerification {
                stage: "focused".to_owned(),
                record_id: "rec-ack-verdict".to_owned(),
            }],
            run_outcome: EngramVerificationRecordRunOutcome::Passed,
        },
        body_digest: "digest-ack-verdict".to_owned(),
    };
    state.note_engram_verification_record_ack(&reg, settled_pass_ack);
    assert!(drain_session_wait_deltas(&mut rx).is_empty());

    // Trigger a write-free same-owner reprojection (e.g., sibling delegation
    // follow-up admission). Neither evidence nor verdict may adopt the failed
    // Settled(Passed) acknowledgement.
    {
        let inner = state.inner.lock().unwrap();
        state.publish_session_waits_for_sessions_locked(&inner, [owner.clone()]);
    }
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    let failed_snap = state.snapshot();
    assert_eq!(failed_snap.session_waits_seq, before_snap.session_waits_seq);
    let failed_wait = &failed_snap.session_waits[&owner][0];
    assert_eq!(failed_wait.satisfied_count, 0);
    assert_eq!(
        failed_wait.members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(failed_wait.members[0].reason, "running");
    assert_eq!(
        failed_wait.members[0].verdict,
        Some(SessionWaitRunVerdict::None)
    );
    assert_eq!(
        failed_wait.members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    // Restoring persistence and completing a durable state commit clears the
    // unpersisted override and publishes Satisfied / passed / Pass / Settled
    // with satisfiedCount == 1.
    state.persistence_path = saved_path;
    {
        let mut inner = state.inner.lock().unwrap();
        state.commit_locked(&mut inner).unwrap();
    }
    let deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas.len(), 1);
    let final_snap = state.snapshot();
    assert_eq!(
        final_snap.session_waits_seq,
        before_snap.session_waits_seq + 1
    );
    let final_wait = &final_snap.session_waits[&owner][0];
    assert_eq!(final_wait.satisfied_count, 1);
    assert_eq!(
        final_wait.members[0].condition,
        SessionWaitMemberCondition::Satisfied
    );
    assert_eq!(final_wait.members[0].reason, "passed");
    assert_eq!(
        final_wait.members[0].verdict,
        Some(SessionWaitRunVerdict::Pass)
    );
    assert_eq!(
        final_wait.members[0].evidence,
        Some(SessionWaitRunEvidence::Settled)
    );
}

#[tokio::test]
async fn v14_merged_card_observation_fence_settlement_refreshes_execution_wait() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let (persist_tx, persist_rx) = mpsc::channel();
    state.persist_tx = persist_tx;

    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v14-merged-card-observation-fence");
    let card_run_id = "test-v14-merged-card";
    let card_run_dir = root.join(".git").join("review-runs").join(card_run_id);
    fs::create_dir_all(&card_run_dir).unwrap();
    let project_id = create_test_project(&state, &root, "MergedCardObsFence");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let (runtime, _input_rx) = test_codex_runtime_handle("merged-card-obs-fence");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
    }

    let request = json!({
        "runId": card_run_id,
        "root": test_run_display_path(&root),
        "owner": owner,
        "creatorPid": std::process::id(),
        "started": "2026-12-15T06:00:00.000Z",
        "full": false,
        "detached": false,
        "input": "commit",
        "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}]
    });
    let results = json!({
        "runId": card_run_id,
        "state": "running",
        "pid": std::process::id(),
        "started": "2026-12-15T06:00:00.000Z",
        "full": false,
        "stages": [{
            "name": "focused",
            "state": "running",
            "started": "2026-12-15T06:00:01.000Z",
            "command": ["cargo", "test"]
        }]
    });
    fs::write(
        card_run_dir.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    fs::write(
        card_run_dir.join("results.json"),
        serde_json::to_vec(&results).unwrap(),
    )
    .unwrap();
    let TestRunJson::Parsed(parsed_request, _, _) =
        test_run_read_json(&card_run_dir.join("request.json"))
    else {
        panic!("expected valid request.json");
    };
    let request_identity = test_run_registration_identity(&parsed_request)
        .ok()
        .expect("request identity should parse");
    assert!(
        state.refresh_test_runs(),
        "launcher card should be indexed before merging observation"
    );

    let recv_obs_fence = |target_id: &str| loop {
        let request = persist_rx
            .try_recv()
            .expect("expected queued observation persistence fence");
        if let PersistRequest::Fence(fence) = request
            && matches!(
                &fence.target,
                PersistFenceTarget::TestRunObservation(obs) if obs.execution_id == target_id
            )
        {
            break fence;
        }
    };

    let start_durable_obs = |key: &str| -> String {
        state.note_engram_command_started(
            &owner,
            &EngramObservationProvenance::Ambient,
            key,
            Some("cargo test"),
            Some(&test_run_display_path(&root)),
        );
        let id = state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
            .unwrap()
            .execution_id
            .clone();
        let fence = recv_obs_fence(&id);
        fence.finish(Ok(()));
        state.step_test_command_observation_persistence();
        id
    };
    let obs_a = start_durable_obs("merged-obs-a");
    let obs_b = start_durable_obs("merged-obs-b");

    // Associate obs_a with the indexed launcher card so TestRunChanged emits
    // the canonical artifact run_id rather than obs_a's raw execution id.
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_a, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: card_run_id.to_owned(),
                    run_directory: test_run_display_path(&card_run_dir),
                    request_identity: Some(request_identity.clone()),
                    terminal_digest: None,
                });
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
    }
    recv_obs_fence(&obs_a).finish(Ok(()));
    state.step_test_command_observation_persistence();

    let wait_resp = state
        .create_test_run_wait(
            &owner,
            serde_json::from_value(json!({"runIds": [&obs_a, &obs_b], "mode": "all"})).unwrap(),
        )
        .unwrap();
    assert!(!wait_resp.resume_prompt_queued);
    while persist_rx.try_recv().is_ok() {}

    let before_snap = state.snapshot();
    assert_eq!(before_snap.session_waits[&owner][0].members[0].id, obs_a);
    assert_eq!(
        before_snap.session_waits[&owner][0].members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(
        before_snap.session_waits[&owner][0].members[0].reason,
        "running"
    );
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();

    // 1. Mutate obs_a while its background fence is pending: tracking delta
    //    names the merged launcher card, while the execution-pinned wait member
    //    keeps its previous Outstanding / running view.
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_a, |row| {
                row.summary.state = TestRunState::Unknown;
                row.summary.interrupted = true;
                row.monitoring_interrupted_at = Some(test_run_timestamp());
                row.summary.error = Some("Operator stopped monitoring".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
    }
    let fence = recv_obs_fence(&obs_a);

    let mut saw_merged_card_pending_delta = false;
    let mut pending_wait_deltas = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event) = serde_json::from_str::<DeltaEvent>(&payload) {
            match event {
                DeltaEvent::TestRunChanged { ref run, .. } if run.run_id == card_run_id => {
                    saw_merged_card_pending_delta = true;
                }
                DeltaEvent::TestRunsInvalidated {
                    internal: Some(ref original),
                    ..
                } if matches!(
                    original.as_ref(),
                    DeltaEvent::TestRunChanged { run, .. } if run.run_id == card_run_id
                ) =>
                {
                    saw_merged_card_pending_delta = true;
                }
                DeltaEvent::SessionWaitsUpdated { .. } => pending_wait_deltas.push(event),
                _ => {}
            }
        }
    }
    assert!(
        saw_merged_card_pending_delta,
        "merged observation change must emit tracking delta under canonical card run id"
    );
    assert!(pending_wait_deltas.is_empty());
    assert_eq!(
        state.snapshot().session_waits_seq,
        before_snap.session_waits_seq
    );
    assert_eq!(
        state.snapshot().session_waits[&owner][0].members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(
        state.snapshot().session_waits[&owner][0].members[0].reason,
        "running"
    );

    // 2. Fence settles with Ok(()): tracking delta still carries the merged
    //    launcher card id, and wait publication emits exactly one
    //    SessionWaitsUpdated advancing session_waits_seq by 1.
    fence.finish(Ok(()));
    state.step_test_command_observation_persistence();

    let mut saw_merged_card_settled_delta = false;
    let mut settled_wait_deltas = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event) = serde_json::from_str::<DeltaEvent>(&payload) {
            match event {
                DeltaEvent::TestRunChanged { ref run, .. } if run.run_id == card_run_id => {
                    saw_merged_card_settled_delta = true;
                }
                DeltaEvent::TestRunsInvalidated {
                    internal: Some(ref original),
                    ..
                } if matches!(
                    original.as_ref(),
                    DeltaEvent::TestRunChanged { run, .. } if run.run_id == card_run_id
                ) =>
                {
                    saw_merged_card_settled_delta = true;
                }
                DeltaEvent::SessionWaitsUpdated { .. } => settled_wait_deltas.push(event),
                _ => {}
            }
        }
    }
    assert!(
        saw_merged_card_settled_delta,
        "merged observation settlement must emit tracking delta under canonical card run id"
    );
    assert_eq!(
        settled_wait_deltas.len(),
        1,
        "successful merged observation fence must publish exactly one wait update"
    );
    let settled_snap = state.snapshot();
    assert_eq!(
        settled_snap.session_waits_seq,
        before_snap.session_waits_seq + 1
    );
    let settled_a = &settled_snap.session_waits[&owner][0].members[0];
    assert_eq!(settled_a.condition, SessionWaitMemberCondition::Unknown);
    assert_eq!(settled_a.reason, "interrupted");
    assert_eq!(settled_a.verdict, Some(SessionWaitRunVerdict::Unknown));
    let api_state = get_api_state(&state).await;
    let rows = mailbox_peer_session_listing(&api_state, false);
    let owner_row = rows.iter().find(|row| row["sessionId"] == owner).unwrap();
    assert_eq!(owner_row["waits"][0]["members"][0]["condition"], "unknown");
    assert_eq!(owner_row["waits"][0]["members"][0]["reason"], "interrupted");

    // 3. A subsequent settlement that changes nothing publishes no wait delta
    //    and leaves session_waits_seq unchanged.
    {
        let mut inner = state.inner.lock().unwrap();
        let unchanged = inner.test_run_observations[&obs_a].clone();
        state.persist_test_command_observation_locked(&mut inner, unchanged);
    }
    recv_obs_fence(&obs_a).finish(Ok(()));
    state.step_test_command_observation_persistence();
    assert!(
        drain_session_wait_deltas(&mut rx).is_empty(),
        "no-op merged observation settlement must not publish a wait delta"
    );
    assert_eq!(
        state.snapshot().session_waits_seq,
        settled_snap.session_waits_seq
    );
}

#[tokio::test]
async fn v15_synchronous_merged_card_observation_writes_refresh_execution_waits() {
    let state = test_app_state();
    state.shutdown_persist_blocking();

    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v15-sync-merged-card-obs");
    let card_single_id = "test-v15-merged-single";
    let card_batch_id = "test-v15-merged-batch";
    let card_single_dir = root.join(".git").join("review-runs").join(card_single_id);
    let card_batch_dir = root.join(".git").join("review-runs").join(card_batch_id);
    fs::create_dir_all(&card_single_dir).unwrap();
    fs::create_dir_all(&card_batch_dir).unwrap();
    let project_id = create_test_project(&state, &root, "SyncMergedCardObs");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let (runtime, _input_rx) = test_codex_runtime_handle("sync-merged-card-obs");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
    }

    let write_running_card = |run_id: &str, run_dir: &FsPath| -> String {
        let request = json!({
            "runId": run_id,
            "root": test_run_display_path(&root),
            "owner": owner,
            "creatorPid": std::process::id(),
            "started": "2026-12-15T06:00:00.000Z",
            "full": false,
            "detached": false,
            "input": "commit",
            "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}]
        });
        let results = json!({
            "runId": run_id,
            "state": "running",
            "pid": std::process::id(),
            "started": "2026-12-15T06:00:00.000Z",
            "full": false,
            "stages": [{
                "name": "focused",
                "state": "running",
                "started": "2026-12-15T06:00:01.000Z",
                "command": ["cargo", "test"]
            }]
        });
        fs::write(
            run_dir.join("request.json"),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        fs::write(
            run_dir.join("results.json"),
            serde_json::to_vec(&results).unwrap(),
        )
        .unwrap();
        let TestRunJson::Parsed(parsed_request, _, _) =
            test_run_read_json(&run_dir.join("request.json"))
        else {
            panic!("expected valid request.json");
        };
        test_run_registration_identity(&parsed_request)
            .ok()
            .expect("request identity should parse")
    };
    let req_single = write_running_card(card_single_id, &card_single_dir);
    let req_batch = write_running_card(card_batch_id, &card_batch_dir);
    assert!(state.refresh_test_runs());

    let start_sync_obs = |key: &str, card: Option<(&str, &FsPath, &str)>| -> String {
        state.note_engram_command_started(
            &owner,
            &EngramObservationProvenance::Ambient,
            key,
            Some("cargo test"),
            Some(&test_run_display_path(&root)),
        );
        let id = state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
            .unwrap()
            .execution_id
            .clone();
        if let Some((card_id, card_dir, req_id)) = card {
            let mut inner = state.inner.lock().unwrap();
            let row = inner
                .test_run_observations
                .update(&id, |row| {
                    row.artifact = Some(TestRunObservedArtifact {
                        run_id: card_id.to_owned(),
                        run_directory: test_run_display_path(card_dir),
                        request_identity: Some(req_id.to_owned()),
                        terminal_digest: None,
                    });
                    row.clone()
                })
                .unwrap();
            state.persist_test_command_observation_locked(&mut inner, row);
        }
        id
    };
    let obs_single = start_sync_obs(
        "sync-merged-single",
        Some((card_single_id, &card_single_dir, &req_single)),
    );
    let obs_batch = start_sync_obs(
        "sync-merged-batch",
        Some((card_batch_id, &card_batch_dir, &req_batch)),
    );
    let obs_sibling = start_sync_obs("sync-merged-sibling", None);

    let wait_resp = state
        .create_test_run_wait(
            &owner,
            serde_json::from_value(
                json!({"runIds": [&obs_single, &obs_batch, &obs_sibling], "mode": "all"}),
            )
            .unwrap(),
        )
        .unwrap();
    assert!(!wait_resp.resume_prompt_queued);

    let before_snap = state.snapshot();
    assert_eq!(
        before_snap.session_waits[&owner][0].members[0].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(
        before_snap.session_waits[&owner][0].members[1].condition,
        SessionWaitMemberCondition::Outstanding
    );
    let mut rx = state.state_broadcast_senders.delta_events.subscribe();

    // 1. Single-row synchronous persistence of merged observation obs_single.
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_single, |row| {
                row.summary.state = TestRunState::Unknown;
                row.summary.interrupted = true;
                row.monitoring_interrupted_at = Some(test_run_timestamp());
                row.summary.error = Some("Provider stopped".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
    }
    let mut saw_single_card = false;
    let mut single_wait_deltas = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event) = serde_json::from_str::<DeltaEvent>(&payload) {
            match event {
                DeltaEvent::TestRunChanged { ref run, .. } if run.run_id == card_single_id => {
                    saw_single_card = true;
                }
                DeltaEvent::TestRunsInvalidated {
                    internal: Some(ref original),
                    ..
                } if matches!(
                    original.as_ref(),
                    DeltaEvent::TestRunChanged { run, .. } if run.run_id == card_single_id
                ) =>
                {
                    saw_single_card = true;
                }
                DeltaEvent::SessionWaitsUpdated { .. } => single_wait_deltas.push(event),
                _ => {}
            }
        }
    }
    assert!(saw_single_card);
    assert_eq!(single_wait_deltas.len(), 1);
    let after_single = state.snapshot();
    assert_eq!(
        after_single.session_waits_seq,
        before_snap.session_waits_seq + 1
    );
    assert_eq!(
        after_single.session_waits[&owner][0].members[0].condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(
        after_single.session_waits[&owner][0].members[0].reason,
        "interrupted"
    );

    // 2. Batch synchronous persistence of merged observation obs_batch.
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_batch, |row| {
                row.summary.state = TestRunState::Unknown;
                row.summary.interrupted = true;
                row.monitoring_interrupted_at = Some(test_run_timestamp());
                row.summary.error = Some("Runtime disappeared".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_run_evidence_batch_deferring_compaction_locked(
            &mut inner,
            vec![row],
            Vec::new(),
        );
    }
    let mut saw_batch_card = false;
    let mut batch_wait_deltas = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event) = serde_json::from_str::<DeltaEvent>(&payload) {
            match event {
                DeltaEvent::TestRunChanged { ref run, .. } if run.run_id == card_batch_id => {
                    saw_batch_card = true;
                }
                DeltaEvent::TestRunsInvalidated {
                    internal: Some(ref original),
                    ..
                } if matches!(
                    original.as_ref(),
                    DeltaEvent::TestRunChanged { run, .. } if run.run_id == card_batch_id
                ) =>
                {
                    saw_batch_card = true;
                }
                DeltaEvent::SessionWaitsUpdated { .. } => batch_wait_deltas.push(event),
                _ => {}
            }
        }
    }
    assert!(saw_batch_card);
    assert_eq!(batch_wait_deltas.len(), 1);
    let after_batch = state.snapshot();
    assert_eq!(
        after_batch.session_waits_seq,
        after_single.session_waits_seq + 1
    );
    assert_eq!(
        after_batch.session_waits[&owner][0].members[1].condition,
        SessionWaitMemberCondition::Unknown
    );
    assert_eq!(
        after_batch.session_waits[&owner][0].members[1].reason,
        "interrupted"
    );
    let api_state = get_api_state(&state).await;
    let rows = mailbox_peer_session_listing(&api_state, false);
    let owner_row = rows.iter().find(|row| row["sessionId"] == owner).unwrap();
    assert_eq!(owner_row["waits"][0]["members"][0]["reason"], "interrupted");
    assert_eq!(owner_row["waits"][0]["members"][1]["reason"], "interrupted");
}

#[test]
fn v16_pending_observation_prior_wait_lookup_stays_linear_under_state_lock() {
    let measure_lookup_visits = |wait_count: usize| -> usize {
        let mut state = test_app_state();
        state.shutdown_persist_blocking();
        let (persist_tx, persist_rx) = mpsc::channel();
        state.persist_tx = persist_tx;

        let root = state
            .test_temp_root
            .as_ref()
            .unwrap()
            .path()
            .join(format!("v16-linear-pending-{wait_count}"));
        fs::create_dir_all(&root).unwrap();
        let project_id = create_test_project(&state, &root, "LinearPendingLookup");
        let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
        let (runtime, _input_rx) = test_codex_runtime_handle("linear-pending-lookup");
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&owner).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
        }

        let mut obs_ids = Vec::with_capacity(wait_count);
        for i in 0..wait_count {
            let key = format!("linear-obs-{wait_count}-{i}");
            state.note_engram_command_started(
                &owner,
                &EngramObservationProvenance::Ambient,
                &key,
                Some("cargo test"),
                Some(&test_run_display_path(&root)),
            );
            let id = state
                .inner
                .lock()
                .unwrap()
                .test_run_observations
                .values()
                .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
                .unwrap()
                .execution_id
                .clone();
            loop {
                if let PersistRequest::Fence(fence) = persist_rx.try_recv().unwrap()
                    && matches!(
                        &fence.target,
                        PersistFenceTarget::TestRunObservation(obs) if obs.execution_id == id
                    )
                {
                    fence.finish(Ok(()));
                    break;
                }
            }
            state.step_test_command_observation_persistence();
            let resp = state
                .create_test_run_wait(
                    &owner,
                    serde_json::from_value(json!({"runIds": [&id], "mode": "all"})).unwrap(),
                )
                .unwrap();
            assert!(!resp.resume_prompt_queued);
            obs_ids.push(id);
        }
        while persist_rx.try_recv().is_ok() {}

        // Queue a pending observation fence for every single wait.
        let mut fences = Vec::with_capacity(wait_count);
        for id in &obs_ids {
            {
                let mut inner = state.inner.lock().unwrap();
                let row = inner
                    .test_run_observations
                    .update(id, |row| {
                        row.summary.state = TestRunState::Unknown;
                        row.summary.interrupted = true;
                        row.monitoring_interrupted_at = Some(test_run_timestamp());
                        row.clone()
                    })
                    .unwrap();
                state.persist_test_command_observation_locked(&mut inner, row);
            }
            loop {
                if let PersistRequest::Fence(fence) = persist_rx.try_recv().unwrap()
                    && matches!(
                        &fence.target,
                        PersistFenceTarget::TestRunObservation(obs) if obs.execution_id == *id
                    )
                {
                    fences.push(fence);
                    break;
                }
            }
        }

        TEST_SESSION_WAIT_LOOKUP_VISITS.with(|count| count.set(0));
        {
            let inner = state.inner.lock().unwrap();
            state.publish_session_waits_for_sessions_locked(&inner, [owner.clone()]);
        }
        let visits = TEST_SESSION_WAIT_LOOKUP_VISITS.with(|count| count.get());
        drop(fences);
        visits
    };

    let visits_1 = measure_lookup_visits(1);
    let visits_4 = measure_lookup_visits(4);
    let visits_8 = measure_lookup_visits(8);
    assert!(visits_1 > 0);
    // Strict linear scaling `visits(W) = base + per_wait * W`: delta(1->4) is
    // 3 * per_wait and delta(4->8) is 4 * per_wait, ruling out O(W^2) scans
    // over prior waits under StateInner.
    let delta_1_to_4 = visits_4 - visits_1;
    let delta_4_to_8 = visits_8 - visits_4;
    assert_eq!(delta_1_to_4 % 3, 0);
    let per_wait = delta_1_to_4 / 3;
    assert!(per_wait > 0);
    assert_eq!(delta_4_to_8, 4 * per_wait);
}

#[test]
fn v17_synchronous_ack_recovery_refreshes_previously_overridden_wait_owner() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v17-sync-ack-multi-owner");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "SyncAckMultiOwner");
    let owner_a = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let owner_b = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let run_a_dir = root.join(".git").join("review-runs").join("run-a-sync");
    let run_b_dir = root.join(".git").join("review-runs").join("run-b-sync");
    fs::create_dir_all(&run_a_dir).unwrap();
    fs::create_dir_all(&run_b_dir).unwrap();
    let reg_a = make_bound_registration("run-a-sync", "req-a-sync", &run_a_dir, &owner_a, None);
    let reg_b = make_bound_registration("run-b-sync", "req-b-sync", &run_b_dir, &owner_b, None);

    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert("run-a-sync".to_owned(), reg_a.clone());
        inner
            .test_run_registrations
            .insert("run-b-sync".to_owned(), reg_b.clone());
        inner.test_runs.registered.insert("run-a-sync".to_owned());
        inner.test_runs.registered.insert("run-b-sync".to_owned());
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-a-sync".to_owned(),
            session_id: owner_a.clone(),
            run_ids: vec!["run-a-sync".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-a-sync",
                &run_a_dir,
                &root,
                &owner_a,
                Some("req-a-sync"),
                true,
                true,
            )],
        });
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-b-sync".to_owned(),
            session_id: owner_b.clone(),
            run_ids: vec!["run-b-sync".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:01Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-b-sync",
                &run_b_dir,
                &root,
                &owner_b,
                Some("req-b-sync"),
                true,
                true,
            )],
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let saved_path = state.persistence_path.clone();
    let blocked_dir = root.join("blocked-v17-persist");
    fs::create_dir(&blocked_dir).unwrap();
    state.persistence_path = Arc::new(blocked_dir);

    // 1. Run A's ACK write fails synchronously -> owner A keeps Unknown.
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Received {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-a-sync".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-a".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    // 2. Storage recovers and run B's synchronous ACK persists full state
    //    (including run A's ACK) -> both owner A and owner B refresh together.
    state.persistence_path = saved_path;
    state.note_engram_verification_record_ack(
        &reg_b,
        TestRunVerificationAck::Received {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-b-sync".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-b".to_owned(),
        },
    );
    let deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas.len(), 2);
    let snap = state.snapshot();
    assert_eq!(
        snap.session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );
    assert_eq!(
        snap.session_waits[&owner_b][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );
}

#[test]
fn v18_narrow_observation_commit_recovers_failed_ack_and_skips_unchanged_override() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v18-narrow-ack-recovery");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "NarrowAckRecovery");
    let owner_a = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let owner_c = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let run_a_dir = root.join(".git").join("review-runs").join("run-a-narrow");
    let run_c_dir = root
        .join(".git")
        .join("review-runs")
        .join("run-c-unrelated");
    fs::create_dir_all(&run_a_dir).unwrap();
    fs::create_dir_all(&run_c_dir).unwrap();
    let reg_a = make_bound_registration("run-a-narrow", "req-a-narrow", &run_a_dir, &owner_a, None);
    let reg_c = make_bound_registration(
        "run-c-unrelated",
        "req-c-unrelated",
        &run_c_dir,
        &owner_c,
        None,
    );

    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert(reg_a.run_id.clone(), reg_a.clone());
        inner
            .test_run_registrations
            .insert(reg_c.run_id.clone(), reg_c.clone());
        inner.test_runs.registered.insert("run-a-narrow".to_owned());
        inner
            .test_runs
            .registered
            .insert("run-c-unrelated".to_owned());
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-a-narrow".to_owned(),
            session_id: owner_a.clone(),
            run_ids: vec!["run-a-narrow".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-a-narrow",
                &run_a_dir,
                &root,
                &owner_a,
                Some("req-a-narrow"),
                true,
                true,
            )],
        });
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-c-unrelated".to_owned(),
            session_id: owner_c.clone(),
            run_ids: vec!["run-c-unrelated".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:01Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-c-unrelated",
                &run_c_dir,
                &root,
                &owner_c,
                Some("req-c-unrelated"),
                true,
                true,
            )],
        });
        state.commit_locked(&mut inner).unwrap();
    }

    // Create an unrelated observation row on owner_c's repo so later narrow
    // synchronous observation commits exercise observations.rs:1295 and :1450.
    state.note_engram_command_started(
        &owner_c,
        &EngramObservationProvenance::Ambient,
        "narrow-obs-recovery-key",
        Some("cargo test"),
        Some(&test_run_display_path(&root)),
    );
    let obs_id = state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .find(|row| row.tool_identity == sha256_hex(b"narrow-obs-recovery-key"))
        .unwrap()
        .execution_id
        .clone();

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let saved_path = state.persistence_path.clone();
    let blocked_dir = root.join("blocked-v18-persist");
    fs::create_dir(&blocked_dir).unwrap();
    state.persistence_path = Arc::new(blocked_dir.clone());

    let seq_before = state.snapshot().session_waits_seq;

    // 1. Run A's Received ACK fails synchronously -> owner A retains Unknown.
    let received_ack = TestRunVerificationAck::Received {
        receipt: EngramVerificationRecordReceipt {
            operation: "op-a-narrow".to_owned(),
            producer: "engram".to_owned(),
            verifications: Vec::new(),
            run_outcome: EngramVerificationRecordRunOutcome::Passed,
        },
        body_digest: "digest-a-narrow".to_owned(),
    };
    state.note_engram_verification_record_ack(&reg_a, received_ack.clone());
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(state.snapshot().session_waits_seq, seq_before);
    assert_eq!(
        state.snapshot().session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    // 2. Restore storage and let an unrelated narrow single-row observation
    //    commit succeed synchronously -> only owner A refreshes once, seq + 1.
    state.persistence_path = saved_path.clone();
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_id, |row| {
                row.summary.error = Some("narrow commit 1".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
        assert!(
            inner
                .unpersisted_verification_ack_overrides
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    let deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &owner_a);
            assert_eq!(*seq, seq_before + 1);
            assert_eq!(
                waits[0].members[0].evidence,
                Some(SessionWaitRunEvidence::Received)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }
    let after_single = state.snapshot();
    assert_eq!(after_single.session_waits_seq, seq_before + 1);
    assert_eq!(
        after_single.session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );
    // Re-reading snapshot leaves sequence unchanged.
    assert_eq!(state.snapshot().session_waits_seq, seq_before + 1);

    // 3. Clearing an override whose recovered ACK projects identically to the
    //    already-published evidence (same Received evidence, updated receipt
    //    metadata with matching body_digest) emits zero deltas and leaves
    //    session_waits_seq unchanged.
    state.persistence_path = Arc::new(blocked_dir.clone());
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Received {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-a-narrow-updated".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-a-narrow".to_owned(),
        },
    );
    assert!(
        state
            .inner
            .lock()
            .unwrap()
            .unpersisted_verification_ack_overrides
            .lock()
            .unwrap()
            .contains_key("run-a-narrow")
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());

    state.persistence_path = saved_path.clone();
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_id, |row| {
                row.summary.error = Some("narrow commit 2".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
        assert!(
            inner
                .unpersisted_verification_ack_overrides
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(state.snapshot().session_waits_seq, seq_before + 1);

    // 4. Narrow batch observation commit (observations.rs:1450) also refreshes
    //    only the recovered ACK owner when its evidence changes to Settled.
    state.persistence_path = Arc::new(blocked_dir);
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Settled {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-a-settled".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-a-narrow".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );

    state.persistence_path = saved_path;
    {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_id, |row| {
                row.summary.error = Some("narrow batch commit".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_run_evidence_batch_locked(&mut inner, vec![row], Vec::new());
        assert!(
            inner
                .unpersisted_verification_ack_overrides
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    let batch_deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(batch_deltas.len(), 1);
    match &batch_deltas[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &owner_a);
            assert_eq!(*seq, seq_before + 2);
            assert_eq!(
                waits[0].members[0].evidence,
                Some(SessionWaitRunEvidence::Settled)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }
    let after_batch = state.snapshot();
    assert_eq!(after_batch.session_waits_seq, seq_before + 2);
    assert_eq!(
        after_batch.session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Settled)
    );
    assert_eq!(state.snapshot().session_waits_seq, seq_before + 2);
}

#[test]
fn v19_narrow_followup_admission_and_queued_promotion_recover_failed_ack() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v19-narrow-admission-promotion-ack");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "NarrowAdmissionPromotionAck");
    let owner_a = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let owner_b = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let other_session = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let run_a_dir = root.join(".git").join("review-runs").join("run-a-admit");
    let run_b_dir = root.join(".git").join("review-runs").join("run-b-compact");
    fs::create_dir_all(&run_a_dir).unwrap();
    fs::create_dir_all(&run_b_dir).unwrap();
    let reg_a = make_bound_registration("run-a-admit", "req-a-admit", &run_a_dir, &owner_a, None);
    let reg_b =
        make_bound_registration("run-b-compact", "req-b-compact", &run_b_dir, &owner_b, None);

    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert(reg_a.run_id.clone(), reg_a.clone());
        inner
            .test_run_registrations
            .insert(reg_b.run_id.clone(), reg_b.clone());
        inner.test_runs.registered.insert("run-a-admit".to_owned());
        inner
            .test_runs
            .registered
            .insert("run-b-compact".to_owned());
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-a-admit".to_owned(),
            session_id: owner_a.clone(),
            run_ids: vec!["run-a-admit".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-a-admit",
                &run_a_dir,
                &root,
                &owner_a,
                Some("req-a-admit"),
                true,
                true,
            )],
        });
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "w-b-compact".to_owned(),
            session_id: owner_b.clone(),
            run_ids: vec!["run-b-compact".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:01Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-b-compact",
                &run_b_dir,
                &root,
                &owner_b,
                Some("req-b-compact"),
                true,
                true,
            )],
        });
        state.commit_locked(&mut inner).unwrap();
    }

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let saved_path = state.persistence_path.clone();
    let blocked_dir = root.join("blocked-v19-persist");
    fs::create_dir(&blocked_dir).unwrap();
    let seq_start = state.snapshot().session_waits_seq;

    // 1. Narrow prompt/follow-up admission (full_snapshot=false) recovers a
    //    failed Received ACK and emits exactly one SessionWaitsUpdated delta.
    state.persistence_path = Arc::new(blocked_dir.clone());
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Received {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-a-admit".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-a-admit".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    state.persistence_path = saved_path.clone();
    {
        let mut inner = state.inner.lock().unwrap();
        state
            .commit_followup_prompt_locked_for_session(
                &mut inner,
                None,
                "prompt-narrow-admit",
                false,
                Some(&other_session),
            )
            .unwrap();
        assert!(
            inner
                .unpersisted_verification_ack_overrides
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    let deltas_1 = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas_1.len(), 1);
    match &deltas_1[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &owner_a);
            assert_eq!(*seq, seq_start + 1);
            assert_eq!(
                waits[0].members[0].evidence,
                Some(SessionWaitRunEvidence::Received)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }
    assert_eq!(
        state.snapshot().session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );

    // 2. Queued-turn promotion (commit_persisted_session_delta_locked) recovers
    //    a failed Settled ACK and emits exactly one SessionWaitsUpdated delta.
    state.persistence_path = Arc::new(blocked_dir.clone());
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Settled {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-a-settled".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-a-admit".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );

    state.persistence_path = saved_path.clone();
    {
        let mut inner = state.inner.lock().unwrap();
        state
            .commit_persisted_session_delta_locked(&mut inner, &other_session)
            .unwrap();
        assert!(
            inner
                .unpersisted_verification_ack_overrides
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    let deltas_2 = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas_2.len(), 1);
    match &deltas_2[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &owner_a);
            assert_eq!(*seq, seq_start + 2);
            assert_eq!(
                waits[0].members[0].evidence,
                Some(SessionWaitRunEvidence::Settled)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }
    assert_eq!(
        state.snapshot().session_waits[&owner_a][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Settled)
    );

    // 3. Compacted-only evidence batch (observations.rs:1447) recovers a failed
    //    Received ACK on owner_b.
    state.persistence_path = Arc::new(blocked_dir.clone());
    state.note_engram_verification_record_ack(
        &reg_b,
        TestRunVerificationAck::Received {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-b-compact".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-b-compact".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits[&owner_b][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    state.persistence_path = saved_path.clone();
    {
        let mut inner = state.inner.lock().unwrap();
        let unrelated_compacted = TestRunCompacted {
            compacted: true,
            request_identity: Some("req-unrelated-compacted".to_owned()),
            summary: TestRunSummary {
                registration: TestRunRegistrationView::default(),
                run_id: "run-unrelated-compacted".to_owned(),
                project_id: Some(project_id.clone()),
                worktree: test_run_display_path(&root),
                run_dir: test_run_display_path(&root.join("run-unrelated-compacted")),
                preset: TestRunPreset::Focused,
                command: None,
                command_truncated: false,
                detached: Some(false),
                state: TestRunState::Passed,
                unknown_reason: None,
                interrupted: false,
                current_stage: None,
                stages: Vec::new(),
                owner_session_id: Some(other_session.clone()),
                notify_to: None,
                notify_session_id: None,
                started_at: Some("2026-12-15T05:00:00Z".to_owned()),
                ended_at: Some("2026-12-15T05:01:00Z".to_owned()),
                exit_code: Some(0),
                error: None,
                detail_version: None,
            },
            registration: None,
            observations: Vec::new(),
            request_stamp: TestRunFileStamp::default(),
            results_stamp: TestRunFileStamp::default(),
            reason: "settled".to_owned(),
            artifact_conflict: false,
            artifact_unavailable: false,
        };
        inner.test_run_compacted.insert(
            "run-unrelated-compacted".to_owned(),
            unrelated_compacted.clone(),
        );
        state.persist_test_run_evidence_batch_locked(
            &mut inner,
            Vec::new(),
            vec![unrelated_compacted],
        );
        assert!(
            inner
                .unpersisted_verification_ack_overrides
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    let deltas_3 = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas_3.len(), 1);
    match &deltas_3[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &owner_b);
            assert_eq!(*seq, seq_start + 3);
            assert_eq!(
                waits[0].members[0].evidence,
                Some(SessionWaitRunEvidence::Received)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }

    // 4. Narrow delegation refresh (commit_delegation_refresh_locked) recovers
    //    a failed Settled ACK on owner_b.
    state.persistence_path = Arc::new(blocked_dir);
    state.note_engram_verification_record_ack(
        &reg_b,
        TestRunVerificationAck::Settled {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-b-settled".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-b-compact".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(
        state.snapshot().session_waits[&owner_b][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );

    state.persistence_path = saved_path;
    {
        let mut inner = state.inner.lock().unwrap();
        let affected = BTreeSet::from([other_session]);
        state
            .commit_delegation_refresh_locked(&mut inner, &affected)
            .unwrap();
        assert!(
            inner
                .unpersisted_verification_ack_overrides
                .lock()
                .unwrap()
                .is_empty()
        );
    }
    let deltas_4 = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas_4.len(), 1);
    match &deltas_4[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &owner_b);
            assert_eq!(*seq, seq_start + 4);
            assert_eq!(
                waits[0].members[0].evidence,
                Some(SessionWaitRunEvidence::Settled)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }
    assert_eq!(
        state.snapshot().session_waits[&owner_b][0].members[0].evidence,
        Some(SessionWaitRunEvidence::Settled)
    );
    assert_eq!(state.snapshot().session_waits_seq, seq_start + 4);
}

#[test]
fn v20_rejected_queued_promotion_publishes_recovered_ack_once_with_hold_intact() {
    fn test_message(id: &str) -> Message {
        Message::Text {
            id: id.to_owned(),
            timestamp: "2026-12-15T06:00:00Z".into(),
            author: Author::Assistant,
            text: format!("retained {id}"),
            expanded_text: None,
            source: None,
            attachments: Vec::new(),
        }
    }

    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v20-rejected-promotion-ack");
    fs::create_dir_all(&root).unwrap();
    let run_a_dir = root.join(".git").join("review-runs").join("run-a-reject");
    fs::create_dir_all(&run_a_dir).unwrap();

    let (parent, held_child, _running_child, reg_a, _held_input) = {
        let mut inner = state.inner.lock().unwrap();
        let cwd = root.to_string_lossy().into_owned();
        let parent = inner
            .create_session(Agent::Claude, None, cwd.clone(), None, None)
            .session
            .id;
        let held_child = inner
            .create_session(Agent::Claude, None, cwd.clone(), None, None)
            .session
            .id;
        let running_child = inner
            .create_session(Agent::Claude, None, cwd, None, None)
            .session
            .id;

        let (held_runtime, held_input) = test_claude_runtime_handle("v20-rejected-promotion");
        let child_record = inner.session_mut(&held_child).unwrap();
        for id in ["body-0", "body-1", "body-2"] {
            push_message_on_record(child_record, test_message(id));
        }
        child_record.runtime = SessionRuntime::Claude(held_runtime);
        child_record.session.status = SessionStatus::Idle;
        child_record.session.prompt_history = vec!["earlier prompt".into()];
        child_record.prompt_history_mutation_stamp = child_record.mutation_stamp;
        child_record.set_auto_dispatch_blocked(true);
        let pending = PendingPrompt {
            id: "v20-held-head".to_owned(),
            timestamp: stamp_now(),
            text: "keep the original queued intent".into(),
            expanded_text: None,
            source: None,
            attachments: Vec::new(),
            engram_interrupted: false,
            is_engram_retained: false,
        };
        queue_prompt_on_record(child_record, pending, Vec::new());
        child_record.queued_prompts[0].source = QueuedPromptSource::User;

        let reg_a =
            make_bound_registration("run-a-reject", "req-a-reject", &run_a_dir, &parent, None);
        inner
            .test_run_registrations
            .insert(reg_a.run_id.clone(), reg_a.clone());
        inner.test_runs.registered.insert(reg_a.run_id.clone());

        inner.delegations.push(make_delegation(
            "del-held",
            &parent,
            &held_child,
            DelegationStatus::Running,
        ));
        let held_delegation_index = inner.indexed_delegation("del-held").unwrap();
        let _ = refresh_delegation_from_child_locked(&mut inner, held_delegation_index);
        inner.delegations.push(make_delegation(
            "del-running",
            &parent,
            &running_child,
            DelegationStatus::Running,
        ));
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "dw-v20".to_owned(),
            parent_session_id: parent.clone(),
            delegation_ids: vec!["del-held".to_owned(), "del-running".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
        });
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "tw-v20".to_owned(),
            session_id: parent.clone(),
            run_ids: vec!["run-a-reject".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:01Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "run-a-reject",
                &run_a_dir,
                &root,
                &parent,
                Some("req-a-reject"),
                true,
                true,
            )],
        });
        // Persist the initial state with all three cold-prefix message ids and
        // publish the initial wait views.
        state.commit_locked(&mut inner).unwrap();
        (parent, held_child, running_child, reg_a, held_input)
    };

    // Introduce the isolated SQLite UNIQUE conflict on held_child's own row
    // (same mechanism as persist_queue_promotion_conflict.rs).
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(&held_child).unwrap();
        record.session.messages.remove(0);
        record.session.messages.remove(0);
        record.message_start_index = 2;
        record.session.messages_loaded = false;
        record.session.messages[0] = test_message("body-0");
        record.message_positions = build_message_positions(&record.session.messages);
    }

    // Confirm initial wait views: held_child is NeedsAttention (attention_count=1)
    // and run-a-reject has Unknown evidence.
    let initial = state.snapshot();
    let initial_parent_waits = &initial.session_waits[&parent];
    assert_eq!(initial_parent_waits.len(), 2);
    assert_eq!(initial_parent_waits[0].attention_count, 1);
    assert_eq!(
        initial_parent_waits[0].members[0].condition,
        SessionWaitMemberCondition::NeedsAttention
    );
    assert_eq!(
        initial_parent_waits[1].members[0].evidence,
        Some(SessionWaitRunEvidence::Unknown)
    );

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let saved_path = state.persistence_path.clone();
    let blocked_dir = root.join("blocked-v20-persist");
    fs::create_dir(&blocked_dir).unwrap();
    let seq_before = initial.session_waits_seq;

    // 1. Fail run-a-reject's synchronous Received ACK so an override retains Unknown.
    state.persistence_path = Arc::new(blocked_dir.clone());
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Received {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-v20-reject".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-v20-reject".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    assert_eq!(state.snapshot().session_waits_seq, seq_before);

    // 2. Restore SQLite path and run the real production queue-resume entry point
    //    on held_child. Its own row is rejected by SQLite while metadata saves
    //    run-a-reject's Received ACK. The parent must receive EXACTLY ONE
    //    SessionWaitsUpdated delta (seq + 1), with held_child STILL NeedsAttention
    //    throughout and run-a-reject updated to Received.
    state.persistence_path = saved_path.clone();
    let err = state
        .resume_session_queue(&held_child)
        .err()
        .expect("isolated row conflict must reject queued promotion");
    assert!(
        err.message
            .contains("UNIQUE constraint failed: messages.session_id, messages.message_id"),
        "unexpected error: {}",
        err.message
    );
    assert!(
        state
            .inner
            .lock()
            .unwrap()
            .unpersisted_verification_ack_overrides
            .lock()
            .unwrap()
            .is_empty()
    );

    let deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(
        deltas.len(),
        1,
        "rejected promotion must not emit an intermediate unreleased-hold delta"
    );
    match &deltas[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &parent);
            assert_eq!(*seq, seq_before + 1);
            assert_eq!(waits.len(), 2);
            assert_eq!(waits[0].attention_count, 1);
            assert_eq!(
                waits[0].members[0].condition,
                SessionWaitMemberCondition::NeedsAttention
            );
            assert_eq!(
                waits[1].members[0].evidence,
                Some(SessionWaitRunEvidence::Received)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }

    let after = state.snapshot();
    assert_eq!(after.session_waits_seq, seq_before + 1);
    assert_eq!(after.session_waits[&parent][0].attention_count, 1);
    assert_eq!(
        after.session_waits[&parent][0].members[0].condition,
        SessionWaitMemberCondition::NeedsAttention
    );
    assert_eq!(
        after.session_waits[&parent][1].members[0].evidence,
        Some(SessionWaitRunEvidence::Received)
    );

    // 3. A direct row-rejected commit_session_locked (where the caller does not
    //    republish globally on Err) still immediately publishes a newly recovered
    //    Settled ACK on parent while preserving parent's previously published
    //    delegation hold intact even before the caller rolls back held_child.
    state.persistence_path = Arc::new(blocked_dir);
    state.note_engram_verification_record_ack(
        &reg_a,
        TestRunVerificationAck::Settled {
            receipt: EngramVerificationRecordReceipt {
                operation: "op-v20-settled".to_owned(),
                producer: "engram".to_owned(),
                verifications: Vec::new(),
                run_outcome: EngramVerificationRecordRunOutcome::Passed,
            },
            body_digest: "digest-v20-reject".to_owned(),
        },
    );
    assert!(drain_session_wait_deltas(&mut rx).is_empty());

    state.persistence_path = saved_path;
    {
        let mut inner = state.inner.lock().unwrap();
        let child_record = inner.session_mut(&held_child).unwrap();
        child_record.set_auto_dispatch_blocked(false);
        let err = state
            .commit_session_locked(&mut inner, &held_child)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("UNIQUE constraint failed: messages.session_id, messages.message_id"),
            "unexpected error: {err}"
        );
        // Simulate caller rolling back held_child without calling publish_state_locked.
        inner
            .session_mut(&held_child)
            .unwrap()
            .set_auto_dispatch_blocked(true);
    }

    let deltas_3 = drain_session_wait_deltas(&mut rx);
    assert_eq!(deltas_3.len(), 1);
    match &deltas_3[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &parent);
            assert_eq!(*seq, seq_before + 2);
            assert_eq!(waits.len(), 2);
            assert_eq!(waits[0].attention_count, 1);
            assert_eq!(
                waits[0].members[0].condition,
                SessionWaitMemberCondition::NeedsAttention
            );
            assert_eq!(
                waits[1].members[0].evidence,
                Some(SessionWaitRunEvidence::Settled)
            );
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }
    let final_snap = state.snapshot();
    assert_eq!(final_snap.session_waits_seq, seq_before + 2);
    assert_eq!(final_snap.session_waits[&parent][0].attention_count, 1);
    assert_eq!(
        final_snap.session_waits[&parent][1].members[0].evidence,
        Some(SessionWaitRunEvidence::Settled)
    );
}

#[test]
fn v21_observation_fence_page_coalesces_wait_projection_across_confirmed_runs() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let (persist_tx, persist_rx) = mpsc::channel();
    state.persist_tx = persist_tx;
    state
        .persist_worker_alive
        .store(true, std::sync::atomic::Ordering::Release);

    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v21-observation-page-coalesce");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "ObsPageCoalesce");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let sibling_1 = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let sibling_2 = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let (runtime, _input_rx) = test_codex_runtime_handle("obs-page-coalesce");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
    }

    let recv_obs_fence = |target_id: &str| loop {
        let request = persist_rx
            .try_recv()
            .expect("expected queued observation persistence fence");
        if let PersistRequest::Fence(fence) = request
            && matches!(
                &fence.target,
                PersistFenceTarget::TestRunObservation(obs) if obs.execution_id == target_id
            )
        {
            break fence;
        }
    };

    let start_durable_obs = |key: &str| -> String {
        state.note_engram_command_started(
            &owner,
            &EngramObservationProvenance::Ambient,
            key,
            Some("cargo test"),
            Some(&test_run_display_path(&root)),
        );
        let id = state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
            .unwrap()
            .execution_id
            .clone();
        recv_obs_fence(&id).finish(Ok(()));
        state.step_test_command_observation_persistence();
        id
    };

    let obs_a = start_durable_obs("v21-obs-a");
    let obs_b = start_durable_obs("v21-obs-b");
    let obs_c = start_durable_obs("v21-obs-c");
    let obs_d = start_durable_obs("v21-obs-d");
    let obs_other_1 = start_durable_obs("v21-obs-other-1");
    let obs_other_2 = start_durable_obs("v21-obs-other-2");

    // One 4-member all-mode wait on `owner` plus two unrelated pending waits (W = 3).
    state
        .create_test_run_wait(
            &owner,
            serde_json::from_value(json!({
                "runIds": [&obs_a, &obs_b, &obs_c, &obs_d],
                "mode": "all"
            }))
            .unwrap(),
        )
        .unwrap();
    state
        .create_test_run_wait(
            &sibling_1,
            serde_json::from_value(json!({ "runIds": [&obs_other_1], "mode": "all" })).unwrap(),
        )
        .unwrap();
    state
        .create_test_run_wait(
            &sibling_2,
            serde_json::from_value(json!({ "runIds": [&obs_other_2], "mode": "all" })).unwrap(),
        )
        .unwrap();
    while persist_rx.try_recv().is_ok() {}

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let seq_before = state.snapshot().session_waits_seq;

    let mark_interrupted = |obs_id: &str| {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(obs_id, |row| {
                row.summary.state = TestRunState::Unknown;
                row.summary.interrupted = true;
                row.monitoring_interrupted_at = Some(test_run_timestamp());
                row.summary.error = Some("Operator stopped monitoring".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
    };

    // 1. Complete TWO confirmed fences (obs_a, obs_b) and ONE failed fence (obs_c)
    //    in the SAME observation-persistence page while obs_d keeps the wait live.
    mark_interrupted(&obs_a);
    let fence_a = recv_obs_fence(&obs_a);
    mark_interrupted(&obs_b);
    let fence_b = recv_obs_fence(&obs_b);
    mark_interrupted(&obs_c);
    let fence_c = recv_obs_fence(&obs_c);
    // Drain pending-transition events before settling the page.
    while rx.try_recv().is_ok() {}

    fence_a.finish(Ok(()));
    fence_b.finish(Ok(()));
    fence_c.finish(Err(PersistFenceError::WriteFailed(
        "simulated persistence failure".to_owned(),
    )));

    TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.set(0));
    state.step_test_command_observation_persistence();
    let batch_visits = TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.get());

    // Exact operation count: W=3 waits scanned once for owners + W=3 waits grouped
    // once + 4 members of `owner`'s single affected wait projected once = 10 visits,
    // regardless of N=2 confirmed fences (+ tracking deltas). Without batch
    // coalescing, each fence + tracking delta walked W waits repeatedly.
    assert_eq!(
        batch_visits, 10,
        "page confirmation must coalesce wait scans and projections to one pass"
    );

    let mut changed_ids = BTreeSet::new();
    let mut wait_deltas = Vec::new();
    while let Ok(payload) = rx.try_recv() {
        if let Ok(event) = serde_json::from_str::<DeltaEvent>(&payload) {
            match event {
                DeltaEvent::TestRunChanged { ref run, .. } => {
                    changed_ids.insert(run.run_id.clone());
                }
                DeltaEvent::TestRunsInvalidated {
                    internal: Some(ref original),
                    ..
                } => {
                    if let DeltaEvent::TestRunChanged { run, .. } = original.as_ref() {
                        changed_ids.insert(run.run_id.clone());
                    }
                }
                DeltaEvent::SessionWaitsUpdated { .. } => wait_deltas.push(event),
                _ => {}
            }
        }
    }
    assert!(changed_ids.contains(&obs_a));
    assert!(changed_ids.contains(&obs_b));
    assert!(changed_ids.contains(&obs_c));
    assert_eq!(
        wait_deltas.len(),
        1,
        "two confirmed fences in one page must emit exactly one SessionWaitsUpdated delta"
    );
    let snap = state.snapshot();
    assert_eq!(snap.session_waits_seq, seq_before + 1);
    let members = &snap.session_waits[&owner][0].members;
    // obs_a and obs_b confirmed -> Unknown/interrupted; obs_c failed persistence -> kept Running.
    assert_eq!(members[0].condition, SessionWaitMemberCondition::Unknown);
    assert_eq!(members[0].reason, "interrupted");
    assert_eq!(members[1].condition, SessionWaitMemberCondition::Unknown);
    assert_eq!(members[1].reason, "interrupted");
    assert_eq!(
        members[2].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(members[2].reason, "running");
    assert_eq!(
        members[3].condition,
        SessionWaitMemberCondition::Outstanding
    );
}

#[test]
fn v22_deleting_owning_project_projects_observation_member_as_record_missing_in_snapshot_and_sse() {
    let mut state = test_app_state();
    state.shutdown_persist_blocking();
    let (persist_tx, persist_rx) = mpsc::channel();
    state.persist_tx = persist_tx;
    state
        .persist_worker_alive
        .store(true, std::sync::atomic::Ordering::Release);

    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("v22-project-removed-observation");
    fs::create_dir_all(&root).unwrap();
    let project_id = create_test_project(&state, &root, "ObsProjectRemoved");
    let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);
    let (runtime, _input_rx) = test_codex_runtime_handle("obs-project-removed");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
    }

    let recv_obs_fence = |target_id: &str| loop {
        let request = persist_rx
            .try_recv()
            .expect("expected queued observation persistence fence");
        if let PersistRequest::Fence(fence) = request
            && matches!(
                &fence.target,
                PersistFenceTarget::TestRunObservation(obs) if obs.execution_id == target_id
            )
        {
            break fence;
        }
    };

    let start_durable_obs = |key: &str| -> String {
        state.note_engram_command_started(
            &owner,
            &EngramObservationProvenance::Ambient,
            key,
            Some("cargo test"),
            Some(&test_run_display_path(&root)),
        );
        let id = state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
            .unwrap()
            .execution_id
            .clone();
        recv_obs_fence(&id).finish(Ok(()));
        state.step_test_command_observation_persistence();
        id
    };

    let obs_durable = start_durable_obs("v22-obs-durable");
    let obs_unconfirmed = start_durable_obs("v22-obs-unconfirmed");

    // Register a pending all-mode wait over the two local observations via the
    // production path, then add an unconfirmed remote member so the mixed wait
    // remains pending even after the owning project is deleted.
    let created = state
        .create_test_run_wait(
            &owner,
            serde_json::from_value(json!({
                "runIds": [&obs_durable, &obs_unconfirmed],
                "mode": "all"
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(!created.resume_prompt_queued);
    let wait_id = created.wait.id.clone();

    let remote_host = FederationHostIdentity {
        host_id: "932a546b-4ab2-49a7-a5cb-499cbfac2eab".to_owned(),
        host_generation: 2,
    };
    {
        let mut inner = state.inner.lock().unwrap();
        let owner_creation_id = inner.sessions[inner.find_session_index(&owner).unwrap()]
            .federation_native_creation_id
            .clone();
        let mut remote_label =
            make_local_run_label("run-remote-v22", &root, &root, &owner, None, false, false);
        remote_label.remote = Some(RemoteTestRunWaitLabel {
            host: remote_host.clone(),
            project_id: project_id.clone(),
            creation_id: owner_creation_id,
            project_scope: Some("github.com/grlap/TermAl".to_owned()),
            identity: None,
            facts: None,
            detail: "association_stale: awaiting authenticated native origin facts".to_owned(),
            confirmed: false,
        });
        let wait = inner
            .test_run_waits
            .iter_mut()
            .find(|wait| wait.id == wait_id)
            .unwrap();
        wait.run_ids.push("run-remote-v22".to_owned());
        wait.runs.push(remote_label);
        state.commit_locked(&mut inner).unwrap();
    }
    while persist_rx.try_recv().is_ok() {}

    // Queue an unconfirmed interruption on the second local observation. While
    // the owning project still exists, projection must hold its prior running
    // view until the persistence fence settles.
    let _pending_fence = {
        let mut inner = state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .update(&obs_unconfirmed, |row| {
                row.summary.state = TestRunState::Unknown;
                row.summary.interrupted = true;
                row.monitoring_interrupted_at = Some(test_run_timestamp());
                row.summary.error = Some("Operator stopped monitoring".to_owned());
                row.clone()
            })
            .unwrap();
        state.persist_test_command_observation_locked(&mut inner, row);
        drop(inner);
        recv_obs_fence(&obs_unconfirmed)
    };

    let before_snap = state.snapshot();
    let before_wait = &before_snap.session_waits[&owner][0];
    assert_eq!(before_wait.wait_id, wait_id);
    assert_eq!(before_wait.project_id.as_deref(), Some(project_id.as_str()));
    assert_eq!(before_wait.mode, SessionWaitMode::All);
    assert_eq!(before_wait.members.len(), 3);
    for idx in 0..2 {
        assert_eq!(
            before_wait.members[idx].origin,
            SessionWaitMemberOrigin::Local
        );
        assert_eq!(
            before_wait.members[idx].condition,
            SessionWaitMemberCondition::Outstanding
        );
        assert_eq!(before_wait.members[idx].reason, "running");
        assert_eq!(
            before_wait.members[idx].verdict,
            Some(SessionWaitRunVerdict::None)
        );
        assert_eq!(
            before_wait.members[idx].evidence,
            Some(SessionWaitRunEvidence::NotApplicable)
        );
        assert_eq!(before_wait.members[idx].awaiting_record, Some(false));
    }
    assert_eq!(
        before_wait.members[2].origin,
        SessionWaitMemberOrigin::Remote {
            host_id: remote_host.host_id.clone(),
            host_generation: remote_host.host_generation,
        }
    );
    assert_eq!(
        before_wait.members[2].condition,
        SessionWaitMemberCondition::Outstanding
    );
    assert_eq!(before_wait.members[2].reason, "unconfirmed");

    let mut rx = state.state_broadcast_senders.delta_events.subscribe();
    let seq_before = before_snap.session_waits_seq;

    let deleted_snap = state.delete_project(&project_id).unwrap();

    let deltas = drain_session_wait_deltas(&mut rx);
    assert_eq!(
        deltas.len(),
        1,
        "deleting the owning project must publish exactly one SessionWaitsUpdated delta"
    );
    let assert_post_delete_wait = |wait: &SessionWaitView| {
        assert_eq!(wait.wait_id, wait_id);
        assert_eq!(wait.project_id, None);
        assert_eq!(wait.mode, SessionWaitMode::All);
        assert_eq!(wait.registration, SessionWaitRegistrationState::Pending);
        assert_eq!(wait.members.len(), 3);
        for (idx, expected_id) in [(0, obs_durable.as_str()), (1, obs_unconfirmed.as_str())] {
            let member = &wait.members[idx];
            assert_eq!(member.id, expected_id);
            assert_eq!(member.origin, SessionWaitMemberOrigin::Local);
            assert_eq!(member.condition, SessionWaitMemberCondition::Unknown);
            assert_eq!(member.reason, "recordMissing");
            assert_eq!(member.verdict, Some(SessionWaitRunVerdict::Unknown));
            assert_eq!(member.evidence, Some(SessionWaitRunEvidence::NotApplicable));
            assert_eq!(member.awaiting_record, Some(false));
        }
        assert_eq!(wait.members[2].id, "run-remote-v22");
        assert_eq!(
            wait.members[2].condition,
            SessionWaitMemberCondition::Outstanding
        );
        assert_eq!(wait.members[2].reason, "unconfirmed");
        assert_eq!(wait.members[2].verdict, Some(SessionWaitRunVerdict::None));
        assert_eq!(wait.members[2].evidence, None);
    };

    match &deltas[0] {
        DeltaEvent::SessionWaitsUpdated {
            session_id,
            seq,
            waits,
            ..
        } => {
            assert_eq!(session_id, &owner);
            assert_eq!(*seq, seq_before + 1);
            assert_eq!(waits.len(), 1);
            assert_post_delete_wait(&waits[0]);
        }
        _ => panic!("expected SessionWaitsUpdated"),
    }

    assert_eq!(deleted_snap.session_waits_seq, seq_before + 1);
    assert_eq!(deleted_snap.session_waits[&owner].len(), 1);
    assert_post_delete_wait(&deleted_snap.session_waits[&owner][0]);

    let snap_after = state.snapshot();
    assert_eq!(snap_after.session_waits_seq, seq_before + 1);
    assert_post_delete_wait(&snap_after.session_waits[&owner][0]);

    // Running wait refresh keeps the mixed all-mode wait pending (remote member
    // is still outstanding) and emits no duplicate delta while projection keeps
    // matching the producer's `unknown`/`recordMissing` verdict.
    state.refresh_test_run_waits();
    assert_eq!(state.inner.lock().unwrap().test_run_waits.len(), 1);
    assert!(drain_session_wait_deltas(&mut rx).is_empty());
    let snap_post_refresh = state.snapshot();
    assert_eq!(snap_post_refresh.session_waits_seq, seq_before + 1);
    assert_post_delete_wait(&snap_post_refresh.session_waits[&owner][0]);
}

#[test]
fn pre_first_scan_boot_projection_keeps_unindexed_local_wait_members_pending_until_first_scan() {
    for (label, keep_first_run_on_disk) in
        [("present-and-absent", true), ("empty-first-scan", false)]
    {
        let state = test_app_state();
        let root = state
            .test_temp_root
            .as_ref()
            .unwrap()
            .path()
            .join(format!("pre-first-scan-boot-{label}"));
        fs::create_dir_all(&root).unwrap();
        let project_id = create_test_project(&state, &root, &format!("PreFirstScan-{label}"));
        let owner = create_test_project_session(&state, Agent::Codex, &project_id, &root);

        let write_running_discovery = |run_id: &str| -> PathBuf {
            let dir = root.join(".git").join("review-runs").join(run_id);
            fs::create_dir_all(&dir).unwrap();
            let req = json!({
                "runId": run_id,
                "root": test_run_display_path(&root),
                "owner": owner,
                "creatorPid": std::process::id(),
                "started": "2026-12-16T06:00:00.000Z",
                "full": false,
                "detached": false,
                "input": "commit",
                "stages": [{"name": "focused", "command": "cargo", "args": ["test"]}]
            });
            let res = json!({
                "runId": run_id,
                "state": "running",
                "pid": std::process::id(),
                "started": "2026-12-16T06:00:00.000Z",
                "full": false,
                "stages": [{
                    "name": "focused",
                    "state": "running",
                    "started": "2026-12-16T06:00:01.000Z",
                    "command": ["cargo", "test"]
                }]
            });
            fs::write(dir.join("request.json"), serde_json::to_vec(&req).unwrap()).unwrap();
            fs::write(dir.join("results.json"), serde_json::to_vec(&res).unwrap()).unwrap();
            dir
        };

        let first_id = format!("test-boot-first-{label}");
        let second_id = format!("test-boot-second-{label}");
        let first_dir = write_running_discovery(&first_id);
        let second_dir = write_running_discovery(&second_id);
        assert!(state.refresh_test_runs());

        let created = state
            .create_test_run_wait(
                &owner,
                serde_json::from_value(json!({
                    "runIds": [&first_id, &second_id],
                    "mode": "all"
                }))
                .unwrap(),
            )
            .unwrap();
        assert!(!created.resume_prompt_queued);
        let wait_id = created.wait.id.clone();

        let persistence_path = state.persistence_path.as_ref().clone();
        state.shutdown_persist_blocking();

        // Remove the second run directory (and in the empty-first-scan case,
        // the first as well) before rebooting so the first startup scan must
        // confirm presence or absence from disk.
        fs::remove_dir_all(&second_dir).unwrap();
        if !keep_first_run_on_disk {
            fs::remove_dir_all(&first_dir).unwrap();
        }

        // Mirror `AppState::new_with_paths` boot state deterministically without
        // starting background discovery/broadcast threads or probing real HOME.
        let loaded = load_state(persistence_path.as_path())
            .expect("persisted SQLite state should load")
            .expect("persisted SQLite state should exist");
        *loaded
            .published_session_waits
            .lock()
            .expect("published session waits mutex poisoned") =
            crate::session_waits::PublishedSessionWaits::from_state_inner(&loaded);
        let reloaded = test_app_state();
        *reloaded.inner.lock().unwrap() = loaded;
        assert!(
            !reloaded.inner.lock().unwrap().test_runs.scanned_once,
            "case {label}: fresh boot must start with scanned_once = false"
        );

        let boot_snap = reloaded.snapshot();
        let boot_wait = boot_snap.session_waits[&owner]
            .iter()
            .find(|wait| wait.wait_id == wait_id)
            .expect("persisted test-run wait should project on boot");
        assert_eq!(boot_wait.members.len(), 2, "case {label}");
        for member in &boot_wait.members {
            assert_eq!(
                member.origin,
                SessionWaitMemberOrigin::Local,
                "case {label}"
            );
            assert_eq!(
                member.condition,
                SessionWaitMemberCondition::Outstanding,
                "case {label}: unindexed local member {} must project Outstanding before first scan",
                member.id
            );
            assert_eq!(member.reason, "pending", "case {label}");
            assert_eq!(
                member.verdict,
                Some(SessionWaitRunVerdict::None),
                "case {label}"
            );
        }

        let mut rx = reloaded.state_broadcast_senders.delta_events.subscribe();
        let seq_before = boot_snap.session_waits_seq;

        let _ = reloaded.refresh_test_runs();
        assert!(
            reloaded.inner.lock().unwrap().test_runs.scanned_once,
            "case {label}: first startup scan must set scanned_once = true"
        );

        let deltas = drain_session_wait_deltas(&mut rx);
        assert_eq!(
            deltas.len(),
            1,
            "case {label}: completing the first scan must publish exactly one SessionWaitsUpdated delta"
        );
        let after_snap = reloaded.snapshot();
        assert_eq!(after_snap.session_waits_seq, seq_before + 1, "case {label}");
        let after_wait = after_snap.session_waits[&owner]
            .iter()
            .find(|wait| wait.wait_id == wait_id)
            .expect("wait should remain listed until wait refresh settles it");
        if keep_first_run_on_disk {
            assert_eq!(
                after_wait.members[0].condition,
                SessionWaitMemberCondition::Outstanding,
                "case {label}: present running run must stay Outstanding after first scan"
            );
            assert_eq!(after_wait.members[0].reason, "running", "case {label}");
            assert_eq!(
                after_wait.members[0].verdict,
                Some(SessionWaitRunVerdict::None),
                "case {label}"
            );
        } else {
            assert_eq!(
                after_wait.members[0].condition,
                SessionWaitMemberCondition::Unknown,
                "case {label}: absent run must become Unknown after empty first scan"
            );
            assert_eq!(
                after_wait.members[0].reason, "recordMissing",
                "case {label}"
            );
            assert_eq!(
                after_wait.members[0].verdict,
                Some(SessionWaitRunVerdict::Unknown),
                "case {label}"
            );
        }
        assert_eq!(
            after_wait.members[1].condition,
            SessionWaitMemberCondition::Unknown,
            "case {label}: absent run must become Unknown after first scan"
        );
        assert_eq!(
            after_wait.members[1].reason, "recordMissing",
            "case {label}"
        );
        assert_eq!(
            after_wait.members[1].verdict,
            Some(SessionWaitRunVerdict::Unknown),
            "case {label}"
        );
        match &deltas[0] {
            DeltaEvent::SessionWaitsUpdated {
                seq,
                session_id,
                waits,
                ..
            } => {
                assert_eq!(*seq, seq_before + 1, "case {label}");
                assert_eq!(session_id, &owner, "case {label}");
                assert_eq!(waits, &after_snap.session_waits[&owner], "case {label}");
            }
            _ => panic!("case {label}: expected SessionWaitsUpdated"),
        }

        // A subsequent unchanged scan must emit no duplicate wait delta.
        let _ = reloaded.refresh_test_runs();
        assert!(
            drain_session_wait_deltas(&mut rx).is_empty(),
            "case {label}: second unchanged scan must emit no duplicate SessionWaitsUpdated delta"
        );
        assert_eq!(
            reloaded.snapshot().session_waits_seq,
            seq_before + 1,
            "case {label}"
        );

        reloaded.shutdown_persist_blocking();
        drop(state);
    }
}
