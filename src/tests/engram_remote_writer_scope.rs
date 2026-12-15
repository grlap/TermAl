use super::*;

#[test]
fn remote_snapshot_writer_discovery_and_note_worktrees_stay_linear() {
    let (turn, worktree) = ordinary_carried_turn("overlap-linear-lookups");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    let remote = proxy.connection.config();
    let writer_process = proxy.connection.writer_process().unwrap();

    // Seed unrelated historical local sessions and several remote proxies.
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let mut remote_summaries = Vec::new();
    let mut hist_local_0 = String::new();
    for idx in 0..20 {
        let session_id =
            create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
        if idx == 0 {
            hist_local_0 = session_id.clone();
        }
        set_status(&turn, &session_id, SessionStatus::Idle);
    }
    let extra_proxies = 6usize;
    for idx in 0..extra_proxies {
        let remote_session_id = format!("remote-extra-{idx}");
        let session_id =
            create_test_project_session(&turn.state, Agent::Codex, &project_id, &turn.root);
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].remote_id = Some(remote.id.clone());
        inner.sessions[index].remote_session_id = Some(remote_session_id.clone());
        inner.sessions[index].session.remote_id = Some(remote.id.clone());
        inner.sessions[index].session.workdir = FOREIGN_WORKDIR.to_owned();
        inner.sessions[index].session.status = SessionStatus::Active;
        inner.sessions[index].session.message_count = 1;
        note_engram_remote_writer_process(&mut inner.sessions[index], Some(&writer_process));
        let mut summary =
            crate::tests::test_state_session_summary_from_session(&inner.sessions[index].session);
        summary.id = remote_session_id;
        summary.remote_id = None;
        summary.message_count = 2;
        remote_summaries.push(summary);
    }

    ordinary_launch_gate(&turn, &worktree, false);
    let total_sessions = turn.state.inner.lock().unwrap().sessions.len();

    // Broad remote snapshot apply with open local check scans `inner.sessions`
    // at most once for discovery (and zero fallback passes when indices match).
    let remote_state = StateResponse {
        revision: 10,
        sessions: remote_summaries,
        orchestrators: Vec::new(),
        projects: Vec::new(),
        ..turn.state.snapshot()
    };
    TEST_REMOTE_SNAPSHOT_WRITER_SESSION_VISITS.with(|c| c.set(0));
    let workdirs = turn.state.prepare_engram_remote_snapshot_writers(
        &remote.id,
        &remote_state,
        None,
        Some(&writer_process),
    );
    let prepare_visits = TEST_REMOTE_SNAPSHOT_WRITER_SESSION_VISITS.with(|c| c.get());
    assert_eq!(
        prepare_visits, total_sessions,
        "prepare pass should scan sessions once, not O(remote_summaries * sessions)"
    );

    TEST_REMOTE_SNAPSHOT_WRITER_SESSION_VISITS.with(|c| c.set(0));
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let outcome = apply_remote_state_if_newer_locked(
            &mut inner,
            &remote.id,
            &remote_state,
            None,
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
            &workdirs,
        );
        assert!(outcome.is_applied());
    }
    let apply_visits = TEST_REMOTE_SNAPSHOT_WRITER_SESSION_VISITS.with(|c| c.get());
    assert!(
        apply_visits <= total_sessions * 2,
        "apply pass should scan sessions at most linearly (got {apply_visits} for {total_sessions} sessions)"
    );

    // Check-boundary writer write-back uses validated index hints with zero
    // fallback scans in steady state, and at most one pass if an index shifted.
    let (probes, resolved) = {
        let mut inner = turn.state.inner.lock().unwrap();
        let owner_index = inner.find_session_index(&turn.session_id).unwrap();
        let probes = engram_unresolved_writers(&mut inner, owner_index);
        assert!(probes.len() >= extra_proxies);
        drop(inner);
        let resolved = engram_resolve_writer_worktrees(probes, &turn.state.remote_registry);
        (resolved.len(), resolved)
    };
    assert!(probes >= extra_proxies);
    TEST_ENGRAM_WRITER_NOTE_FALLBACK_VISITS.with(|c| c.set(0));
    {
        let mut inner = turn.state.inner.lock().unwrap();
        engram_note_writer_worktrees(&mut inner, resolved);
    }
    assert_eq!(
        TEST_ENGRAM_WRITER_NOTE_FALLBACK_VISITS.with(|c| c.get()),
        0,
        "steady-state write-back must hit validated index hints in O(1)"
    );

    // Removing an earlier local session shifts indices; write-back falls back to
    // one single-pass map rather than per-writer linear lookups.
    let shifted_resolved = {
        let mut inner = turn.state.inner.lock().unwrap();
        let owner_index = inner.find_session_index(&turn.session_id).unwrap();
        let probes = engram_unresolved_writers(&mut inner, owner_index);
        drop(inner);
        engram_resolve_writer_worktrees(probes, &turn.state.remote_registry)
    };
    TEST_ENGRAM_WRITER_NOTE_FALLBACK_VISITS.with(|c| c.set(0));
    let remaining_sessions = {
        let mut inner = turn.state.inner.lock().unwrap();
        let victim = inner
            .sessions
            .iter()
            .position(|record| record.session.id == hist_local_0)
            .unwrap();
        inner.sessions.remove(victim);
        let remaining = inner.sessions.len();
        engram_note_writer_worktrees(&mut inner, shifted_resolved);
        remaining
    };
    assert_eq!(
        TEST_ENGRAM_WRITER_NOTE_FALLBACK_VISITS.with(|c| c.get()),
        remaining_sessions,
        "shifted write-back must build at most one single-pass index map"
    );
}

#[test]
fn rolled_back_recovery_snapshot_does_not_fence_open_carried_check() {
    #[derive(Clone, Copy)]
    enum ProxyScopeCase {
        SameWorktree,
        SiblingWorktree,
        ProvenForeignHost,
        SiblingUnprovenProcess,
    }

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (label, case, expect_fence) in [
        ("same-worktree", ProxyScopeCase::SameWorktree, true),
        ("sibling-worktree", ProxyScopeCase::SiblingWorktree, false),
        ("proven-foreign", ProxyScopeCase::ProvenForeignHost, false),
        (
            "sibling-unproven",
            ProxyScopeCase::SiblingUnprovenProcess,
            true,
        ),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("{label}-{check_label}");
            let (turn, worktree) =
                ordinary_carried_turn(&format!("overlap-rollback-recovery-{tag}"));
            let (proxy_workdir, foreign_peer) = match case {
                ProxyScopeCase::SameWorktree => (reported_directory(&worktree), false),
                ProxyScopeCase::SiblingWorktree | ProxyScopeCase::SiblingUnprovenProcess => (
                    reported_directory(&sibling_worktree(
                        &turn,
                        &format!("overlap-rollback-sibling-{tag}"),
                    )),
                    false,
                ),
                ProxyScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            let _local_project_id = create_test_remote_project(
                &turn.state,
                &remote,
                &proxy_workdir,
                "Remote Rollback Project",
                "remote-project-rb",
            );
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}: carried check should open unfenced"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                    assert_eq!(
                        check_overlap(&turn),
                        (false, None),
                        "{tag}: active check should open un-overlapped"
                    );
                }
            }

            // Build a recovery snapshot whose mapped orchestrator references
            // missing sessions so `apply_remote_state_if_newer_locked` rolls back.
            let mut bad_state = sample_remote_orchestrator_state(
                "remote-project-rb",
                &proxy_workdir,
                5,
                OrchestratorInstanceStatus::Running,
            )
            .into_state_response();
            bad_state.sessions.clear();
            let writer_process = proxy.connection.writer_process();
            let mismatched_process = Arc::new(());
            let snapshot_process = match case {
                ProxyScopeCase::SiblingUnprovenProcess => Some(&mismatched_process),
                _ => writer_process.as_ref(),
            };
            let err = turn.state.apply_remote_state_snapshot_with_authority(
                &remote.id,
                None,
                None,
                None,
                None,
                snapshot_process,
                bad_state,
                RemoteSnapshotApplyMode::GateBySnapshotRevision,
            );
            assert!(
                err.is_ok(),
                "{tag}: rolled-back recovery returns Ok without advancing"
            );
            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                    None,
                    "{tag}: a rolled-back recovery snapshot must leave local carried checks unfenced"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn),
                    (false, None),
                    "{tag}: a rolled-back recovery snapshot must leave local active checks un-overlapped"
                ),
            }

            // Now apply an accepted broad snapshot that removes the proxy.
            let accepted_state = StateResponse {
                revision: 6,
                sessions: Vec::new(),
                orchestrators: Vec::new(),
                projects: Vec::new(),
                ..turn.state.snapshot()
            };
            turn.state
                .apply_remote_state_snapshot_with_authority(
                    &remote.id,
                    None,
                    None,
                    None,
                    None,
                    snapshot_process,
                    accepted_state,
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
            match check_kind {
                OpenCheckKind::Carried => {
                    let fence = turn.record(|record| record.engram.carried_checks[0].fence.clone());
                    assert_eq!(
                        fence.is_some(),
                        expect_fence,
                        "{tag}: unexpected carried fence {fence:?}"
                    );
                    match case {
                        ProxyScopeCase::SameWorktree => {
                            let fence = fence.unwrap();
                            assert!(
                                fence.contains(&proxy.session_id)
                                    && fence.contains("there")
                                    && !fence.contains("unresolved workdir"),
                                "{tag}: matching root removal should place writer in root: {fence}"
                            );
                        }
                        ProxyScopeCase::SiblingUnprovenProcess => {
                            let fence = fence.unwrap();
                            assert!(
                                fence.contains(&proxy.session_id)
                                    && fence.contains("unresolved workdir"),
                                "{tag}: unproven process removal must fail closed conservatively: {fence}"
                            );
                        }
                        ProxyScopeCase::SiblingWorktree | ProxyScopeCase::ProvenForeignHost => {}
                    }
                }
                OpenCheckKind::ActiveTurn => {
                    let (overlapped, overlap_cause) = check_overlap(&turn);
                    assert_eq!(
                        overlapped, expect_fence,
                        "{tag}: unexpected active overlap {overlap_cause:?}"
                    );
                    match case {
                        ProxyScopeCase::SameWorktree => {
                            let cause = overlap_cause.unwrap();
                            assert!(
                                cause.contains(&proxy.session_id)
                                    && cause.contains("works in this worktree")
                                    && !cause.contains("inconclusive"),
                                "{tag}: matching root removal should explain local worktree match: {cause}"
                            );
                        }
                        ProxyScopeCase::SiblingUnprovenProcess => {
                            let cause = overlap_cause.unwrap();
                            assert!(
                                cause.contains(&proxy.session_id)
                                    && cause.contains("UNRESOLVED workdir"),
                                "{tag}: unproven process removal must fail closed conservatively: {cause}"
                            );
                        }
                        ProxyScopeCase::SiblingWorktree | ProxyScopeCase::ProvenForeignHost => {
                            assert_eq!(overlap_cause, None, "{tag}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn admitted_bounded_tail_omitting_prior_command_marks_writer_scope() {
    use crate::tests::remote::{
        remote_command_message, remote_text_message, spawn_remote_session_response_server,
    };

    #[derive(Clone, Copy)]
    enum ScopeCase {
        SameWorktree,
        SiblingWorktree,
        ProvenForeignHost,
    }

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (label, case, expect_mark) in [
        ("same-worktree", ScopeCase::SameWorktree, true),
        ("sibling-worktree", ScopeCase::SiblingWorktree, false),
        ("proven-foreign", ScopeCase::ProvenForeignHost, false),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("{label}-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("overlap-bounded-tail-{tag}"));
            let (proxy_workdir, foreign_peer) = match case {
                ScopeCase::SameWorktree => (reported_directory(&worktree), false),
                ScopeCase::SiblingWorktree => (
                    reported_directory(&sibling_worktree(
                        &turn,
                        &format!("overlap-bounded-tail-sibling-{tag}"),
                    )),
                    false,
                ),
                ScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            // Unloaded proxy transcript at count 0 before the owner appends a
            // command (index 0) and final text (index 1) and returns Idle.
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.session.messages.clear();
                record.session.messages_loaded = false;
                record.session.message_count = 0;
                record.message_start_index = 0;
            }
            let mut tail = turn.record(|record| record.session.clone());
            tail.id = PROXY_UPSTREAM_SESSION.to_owned();
            tail.remote_id = None;
            tail.workdir = proxy_workdir.clone();
            tail.status = SessionStatus::Idle;
            tail.messages = vec![remote_text_message("final-text", "done")].into();
            tail.messages_loaded = false;
            tail.message_count = 2;

            let (port, _, server) = spawn_remote_session_response_server(SessionResponse {
                revision: 3,
                session: tail,
                server_instance_id: "remote-test-instance".to_owned(),
            });
            crate::tests::insert_test_remote_connection(
                &turn.state,
                &remote,
                port,
                crate::tests::TestRemoteBridgeOwnership::RequestOnly,
            );
            let connection = turn
                .state
                .remote_registry
                .connections
                .lock()
                .unwrap()
                .get(&remote.id)
                .cloned()
                .unwrap();
            connection.set_test_process(Some(test_remote_process_handle(foreign_peer)));
            let _connection_guard = ProxyWriter {
                session_id: proxy.session_id.clone(),
                connection: connection.clone(),
            };
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
                note_engram_remote_writer_process(record, connection.writer_process().as_ref());
            }

            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}: carried check should open unfenced"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                    assert_eq!(
                        check_overlap(&turn),
                        (false, None),
                        "{tag}: active check should open un-overlapped"
                    );
                }
            }

            // GET /api/sessions/{id}?tail=1 wins the race with SSE: it carries
            // only final text (index 1 of 2), omitting the command at index 0.
            turn.state
                .fetch_remote_session_tail_target(
                    &RemoteSessionTarget {
                        remote: remote.clone(),
                        remote_session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                        local_session_id: proxy.session_id.clone(),
                    },
                    1,
                    None,
                    None,
                    REMOTE_REQUEST_TIMEOUT,
                    None,
                    None,
                    None,
                )
                .unwrap();
            crate::tests::join_test_server(server);

            // Now deliver the older command delta (revision 2); it is stale
            // against the admitted tail watermark (revision 3).
            let stale_cmd = DeltaEvent::MessageCreated {
                revision: 2,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-write-0".to_owned(),
                message_index: 0,
                message_count: 1,
                message: remote_command_message("cmd-write-0", "touch file", ""),
                preview: "touch file".to_owned(),
                status: SessionStatus::Active,
                session_queue: None,
                session_mutation_stamp: None,
                session_seq: Some(3),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            let mut recovery =
                RemoteEventStreamRecovery::with_writer_process(connection.writer_process());
            dispatch_remote_event_with_recovery_and_authority(
                &turn.state,
                &remote.id,
                Some((&remote, &connection)),
                "delta",
                &[serde_json::to_string(&stale_cmd).unwrap()],
                &mut recovery,
            )
            .unwrap();

            match check_kind {
                OpenCheckKind::Carried => {
                    let fence = turn.record(|record| record.engram.carried_checks[0].fence.clone());
                    assert_eq!(
                        fence.is_some(),
                        expect_mark,
                        "{tag}: unexpected carried fence {fence:?}"
                    );
                    if expect_mark {
                        let fence = fence.unwrap();
                        assert!(
                            fence.contains(&proxy.session_id)
                                && fence.contains("transcript advanced")
                                && fence.contains("there"),
                            "{tag}: matching-root omitted tail must mark local root: {fence}"
                        );
                    }
                }
                OpenCheckKind::ActiveTurn => {
                    let (overlapped, cause) = check_overlap(&turn);
                    assert_eq!(
                        overlapped, expect_mark,
                        "{tag}: unexpected active overlap {cause:?}"
                    );
                    if expect_mark {
                        let cause = cause.unwrap();
                        assert!(
                            cause.contains(&proxy.session_id)
                                && cause.contains("works in this worktree"),
                            "{tag}: matching-root omitted tail must explain local root match: {cause}"
                        );
                    } else {
                        assert_eq!(cause, None, "{tag}");
                    }
                }
            }
        }
    }
}

#[test]
fn failed_delta_rolled_back_resync_and_orchestrator_snapshot_removal_mark_scope() {
    use crate::tests::remote::remote_command_message;

    #[derive(Clone, Copy)]
    enum ScopeCase {
        SameWorktree,
        SiblingWorktree,
        ProvenForeignHost,
    }

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (label, case, expect_mark) in [
        ("same-worktree", ScopeCase::SameWorktree, true),
        ("sibling-worktree", ScopeCase::SiblingWorktree, false),
        ("proven-foreign", ScopeCase::ProvenForeignHost, false),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            for with_failed_delta in [true, false] {
                let short_scope = match case {
                    ScopeCase::SameWorktree => "same",
                    ScopeCase::SiblingWorktree => "sib",
                    ScopeCase::ProvenForeignHost => "fgn",
                };
                let short_check = match check_kind {
                    OpenCheckKind::Carried => "c",
                    OpenCheckKind::ActiveTurn => "a",
                };
                let short_tag = format!(
                    "{short_scope}-{short_check}-{}",
                    u8::from(with_failed_delta)
                );
                let tag = format!("{label}-{check_label}-delta-{with_failed_delta}");
                let (turn, worktree) = ordinary_carried_turn(&format!("t1-{short_tag}"));
                let (proxy_workdir, foreign_peer) = match case {
                    ScopeCase::SameWorktree => (reported_directory(&worktree), false),
                    ScopeCase::SiblingWorktree => (
                        reported_directory(&sibling_worktree(&turn, &format!("t1s-{short_tag}"))),
                        false,
                    ),
                    ScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
                };
                let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
                let remote = proxy.connection.config();
                set_status(&turn, &proxy.session_id, SessionStatus::Idle);
                let _local_project_id = create_test_remote_project(
                    &turn.state,
                    &remote,
                    &proxy_workdir,
                    "Remote Orchestrator Removal Project",
                    "remote-project-t1",
                );

                let mut bad_state = sample_remote_orchestrator_state(
                    "remote-project-t1",
                    &proxy_workdir,
                    5,
                    OrchestratorInstanceStatus::Running,
                )
                .into_state_response();
                bad_state.sessions.clear();
                let bad_state_body = serde_json::to_string(&bad_state).unwrap();

                let orch_removal_state = StateResponse {
                    revision: 6,
                    sessions: Vec::new(),
                    orchestrators: Vec::new(),
                    projects: Vec::new(),
                    ..turn.state.snapshot()
                };
                let orch_removal_body = serde_json::to_string(&orch_removal_state).unwrap();

                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                let server = std::thread::spawn(move || {
                    loop {
                        let mut stream = crate::tests::accept_test_connection(
                            &listener,
                            "t1 orchestrator removal listener",
                        );
                        let request = crate::tests::read_test_http_request(&mut stream);
                        if request.request_line.starts_with("GET /api/health ") {
                            crate::tests::write_test_http_response_peer_may_abandon(
                                &mut stream,
                                StatusCode::OK,
                                "application/json",
                                r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                            );
                            continue;
                        }
                        if request
                            .request_line
                            .starts_with("GET /api/sessions/remote-session-1?tail=")
                        {
                            crate::tests::write_test_http_response_peer_may_abandon(
                                &mut stream,
                                StatusCode::NOT_FOUND,
                                "application/json",
                                r#"{"error":"session not found"}"#,
                            );
                            continue;
                        }
                        if request
                            .request_line
                            .starts_with("GET /api/state?nativeOnly=1 ")
                        {
                            crate::tests::write_test_http_response_peer_may_abandon(
                                &mut stream,
                                StatusCode::OK,
                                "application/json",
                                &bad_state_body,
                            );
                            continue;
                        }
                        if request
                            .request_line
                            .starts_with("POST /api/orchestrators/remote-orch-1/stop ")
                        {
                            crate::tests::write_test_http_response_peer_may_abandon(
                                &mut stream,
                                StatusCode::OK,
                                "application/json",
                                &orch_removal_body,
                            );
                            break;
                        }
                        panic!("unexpected request: {}", request.request_line);
                    }
                });

                let (connection, _guard) = attach_test_remote_tunnel(
                    &turn.state,
                    &remote,
                    port,
                    Some(&proxy.session_id),
                    foreign_peer,
                );
                {
                    let mut inner = turn.state.inner.lock().unwrap();
                    let index = inner.find_session_index(&proxy.session_id).unwrap();
                    inner.sessions[index]
                        .apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
                }

                match check_kind {
                    OpenCheckKind::Carried => {
                        ordinary_launch_gate(&turn, &worktree, false);
                        assert_eq!(
                            turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                            None,
                            "{tag}: carried check should open unfenced"
                        );
                    }
                    OpenCheckKind::ActiveTurn => {
                        start_check_in(&turn, &worktree);
                        assert_eq!(
                            check_overlap(&turn),
                            (false, None),
                            "{tag}: active check should open un-overlapped"
                        );
                    }
                }

                if with_failed_delta {
                    let failed_delta = DeltaEvent::MessageCreated {
                        revision: 4,
                        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                        message_id: "cmd-write-t1".to_owned(),
                        message_index: 99,
                        message_count: 100,
                        message: remote_command_message("cmd-write-t1", "touch file", ""),
                        preview: "touch file".to_owned(),
                        status: SessionStatus::Active,
                        session_queue: None,
                        session_mutation_stamp: None,
                        session_seq: Some(3),
                        body_seq_epoch: Some("remote-epoch".to_owned()),
                    };
                    let mut recovery =
                        RemoteEventStreamRecovery::with_writer_process(connection.writer_process());
                    dispatch_remote_event_with_recovery_and_authority(
                        &turn.state,
                        &remote.id,
                        Some((&remote, &connection)),
                        "delta",
                        &[serde_json::to_string(&failed_delta).unwrap()],
                        &mut recovery,
                    )
                    .unwrap();
                    // Option A marks write-bearing deltas on receipt before
                    // repair/rollback; a proven foreign proxy never marks.
                    match check_kind {
                        OpenCheckKind::Carried => assert_eq!(
                            turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                            expect_mark,
                            "{tag}: receipt mark before rolled-back resync mismatch"
                        ),
                        OpenCheckKind::ActiveTurn => assert_eq!(
                            check_overlap(&turn).0,
                            expect_mark,
                            "{tag}: receipt active overlap before rolled-back resync mismatch"
                        ),
                    }
                }

                // Admit an orchestrator snapshot without the proxy through the
                // shared broad-snapshot removal path (`proxy_remote_orchestrator_state_action`).
                turn.state
                    .proxy_remote_orchestrator_state_action(
                        RemoteOrchestratorTarget {
                            local_instance_id: "local-orch-1".to_owned(),
                            remote: remote.clone(),
                            remote_orchestrator_id: "remote-orch-1".to_owned(),
                        },
                        "stop",
                    )
                    .unwrap();
                crate::tests::join_test_server(server);

                assert!(
                    turn.state
                        .inner
                        .lock()
                        .unwrap()
                        .find_remote_session_index(&remote.id, PROXY_UPSTREAM_SESSION)
                        .is_none(),
                    "{tag}: orchestrator snapshot should have pruned the proxy"
                );
                match check_kind {
                    OpenCheckKind::Carried => {
                        let fence =
                            turn.record(|record| record.engram.carried_checks[0].fence.clone());
                        assert_eq!(
                            fence.is_some(),
                            expect_mark,
                            "{tag}: unexpected carried fence {fence:?}"
                        );
                        if expect_mark {
                            let fence = fence.unwrap();
                            assert!(
                                fence.contains(&proxy.session_id) && fence.contains("there"),
                                "{tag}: matching-root mark must identify local root: {fence}"
                            );
                        }
                    }
                    OpenCheckKind::ActiveTurn => {
                        let (overlapped, cause) = check_overlap(&turn);
                        assert_eq!(
                            overlapped, expect_mark,
                            "{tag}: unexpected active overlap {cause:?}"
                        );
                        if expect_mark {
                            let cause = cause.unwrap();
                            assert!(
                                cause.contains(&proxy.session_id)
                                    && cause.contains("works in this worktree"),
                                "{tag}: matching-root overlap must explain local match: {cause}"
                            );
                        } else {
                            assert_eq!(cause, None, "{tag}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn failed_delta_repair_interleaved_with_unrelated_proxy_revision_marks_only_writer_scope() {
    use crate::tests::remote::remote_text_message;

    #[derive(Clone, Copy)]
    enum ScopeCase {
        SameWorktree,
        SiblingWorktree,
        ProvenForeignHost,
    }

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (label, case, expect_mark) in [
        ("same-worktree", ScopeCase::SameWorktree, true),
        ("sibling-worktree", ScopeCase::SiblingWorktree, false),
        ("proven-foreign", ScopeCase::ProvenForeignHost, false),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let short_scope = match case {
                ScopeCase::SameWorktree => "same",
                ScopeCase::SiblingWorktree => "sib",
                ScopeCase::ProvenForeignHost => "fgn",
            };
            let short_check = match check_kind {
                OpenCheckKind::Carried => "c",
                OpenCheckKind::ActiveTurn => "a",
            };
            let tag = format!("{label}-{check_label}");
            let (turn, worktree) =
                ordinary_carried_turn(&format!("t2-{short_scope}-{short_check}"));
            let (proxy_workdir, foreign_peer) = match case {
                ScopeCase::SameWorktree => (reported_directory(&worktree), false),
                ScopeCase::SiblingWorktree => (
                    reported_directory(&sibling_worktree(
                        &turn,
                        &format!("t2s-{short_scope}-{short_check}"),
                    )),
                    false,
                ),
                ScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            let mut repaired = {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.session.messages = vec![remote_text_message("m0", "before")].into();
                record.session.messages_loaded = true;
                record.session.message_count = 1;
                record.message_start_index = 0;
                record.apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
                record.session.clone()
            };
            repaired.id = PROXY_UPSTREAM_SESSION.to_owned();
            repaired.remote_id = None;
            repaired.workdir = proxy_workdir.clone();
            repaired.status = SessionStatus::Idle;
            let mut proxy_b = turn.record(|record| record.session.clone());
            proxy_b.id = "remote-session-b".to_owned();
            proxy_b.remote_id = None;
            proxy_b.workdir = proxy_workdir.clone();
            proxy_b.status = SessionStatus::Idle;
            proxy_b.messages.clear();
            proxy_b.messages_loaded = true;
            proxy_b.message_count = 0;
            let proxy_b_summary = crate::tests::test_state_session_summary_from_session(&proxy_b);
            let state_body = serde_json::to_string(&StateResponse {
                revision: 11,
                sessions: vec![
                    crate::tests::test_state_session_summary_from_session(&repaired),
                    proxy_b_summary.clone(),
                ],
                orchestrators: Vec::new(),
                projects: Vec::new(),
                ..turn.state.snapshot()
            })
            .unwrap();

            let (repair_entered_tx, repair_entered_rx) = std::sync::mpsc::channel::<()>();
            let (release_repair_tx, release_repair_rx) = std::sync::mpsc::channel::<()>();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                loop {
                    let mut stream =
                        crate::tests::accept_test_connection(&listener, "t2 gap repair listener");
                    let request = crate::tests::read_test_http_request(&mut stream);
                    if request.request_line.starts_with("GET /api/health ") {
                        crate::tests::write_test_http_response_peer_may_abandon(
                            &mut stream,
                            StatusCode::OK,
                            "application/json",
                            r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                        );
                        continue;
                    }
                    if request
                        .request_line
                        .starts_with("GET /api/sessions/remote-session-1?tail=")
                    {
                        repair_entered_tx.send(()).unwrap();
                        release_repair_rx
                            .recv_timeout(crate::session::TEST_PHASE_DEADLOCK_GUARD)
                            .expect("unrelated proxy B delta should release A's repair");
                        crate::tests::write_test_http_response_peer_may_abandon(
                            &mut stream,
                            StatusCode::NOT_FOUND,
                            "application/json",
                            r#"{"error":"session not found"}"#,
                        );
                        continue;
                    }
                    if request
                        .request_line
                        .starts_with("GET /api/state?nativeOnly=1 ")
                    {
                        crate::tests::write_test_http_response_peer_may_abandon(
                            &mut stream,
                            StatusCode::OK,
                            "application/json",
                            &state_body,
                        );
                        break;
                    }
                    panic!("unexpected request: {}", request.request_line);
                }
            });

            let (connection, _guard) = attach_test_remote_tunnel(
                &turn.state,
                &remote,
                port,
                Some(&proxy.session_id),
                foreign_peer,
            );
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                    assert_eq!(check_overlap(&turn), (false, None), "{tag}");
                }
            }

            let gap_command = DeltaEvent::CommandUpdate {
                revision: 4,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-a".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch a".to_owned(),
                command_language: Some("shell".to_owned()),
                output: "ok".to_owned(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
                preview: "touch a".to_owned(),
                session_mutation_stamp: None,
                session_seq: Some(3),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            let state_for_a = turn.state.clone();
            let remote_for_a = remote.clone();
            let conn_for_a = connection.clone();
            let payload_a = serde_json::to_string(&gap_command).unwrap();
            let bridge_a = std::thread::spawn(move || {
                let mut recovery =
                    RemoteEventStreamRecovery::with_writer_process(conn_for_a.writer_process());
                dispatch_remote_event_with_recovery_and_authority(
                    &state_for_a,
                    &remote_for_a.id,
                    Some((&remote_for_a, &conn_for_a)),
                    "delta",
                    &[payload_a],
                    &mut recovery,
                )
                .unwrap();
            });

            repair_entered_rx
                .recv_timeout(crate::session::TEST_PHASE_DEADLOCK_GUARD)
                .expect("proxy A repair should reach tail request");

            // Interleave unrelated proxy B advancing the remote-wide revision to 10.
            let delta_b = DeltaEvent::SessionCreated {
                revision: 10,
                session_id: "remote-session-b".to_owned(),
                session: proxy_b_summary,
            };
            let mut recovery_b =
                RemoteEventStreamRecovery::with_writer_process(connection.writer_process());
            dispatch_remote_event_with_recovery_and_authority(
                &turn.state,
                &remote.id,
                Some((&remote, &connection)),
                "delta",
                &[serde_json::to_string(&delta_b).unwrap()],
                &mut recovery_b,
            )
            .unwrap();

            release_repair_tx.send(()).unwrap();
            bridge_a.join().unwrap();
            crate::tests::join_test_server(server);

            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    expect_mark,
                    "{tag}"
                ),
                OpenCheckKind::ActiveTurn => {
                    assert_eq!(check_overlap(&turn).0, expect_mark, "{tag}")
                }
            }
        }
    }
}

#[test]
fn public_tail_and_bridge_delta_mark_in_both_orders() {
    use crate::tests::remote::{remote_text_message, spawn_remote_session_response_server};

    #[derive(Clone, Copy)]
    enum ScopeCase {
        SameWorktree,
        ProvenForeignHost,
    }

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (label, case, expect_mark) in [
        ("same-worktree", ScopeCase::SameWorktree, true),
        ("proven-foreign", ScopeCase::ProvenForeignHost, false),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            for tail_first in [true, false] {
                let tag = format!("{label}-{check_label}-tail-first-{tail_first}");
                let (turn, worktree) =
                    ordinary_carried_turn(&format!("overlap-t3-tail-bridge-order-{tag}"));
                let (proxy_workdir, foreign_peer) = match case {
                    ScopeCase::SameWorktree => (reported_directory(&worktree), false),
                    ScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
                };
                let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
                let remote = proxy.connection.config();
                set_status(&turn, &proxy.session_id, SessionStatus::Idle);

                let mut public_tail = {
                    let mut inner = turn.state.inner.lock().unwrap();
                    let index = inner.find_session_index(&proxy.session_id).unwrap();
                    let record = &mut inner.sessions[index];
                    record.session.messages = vec![remote_text_message("m0", "unchanged")].into();
                    record.session.messages_loaded = true;
                    record.session.message_count = 1;
                    record.message_start_index = 0;
                    record.apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
                    record.session.clone()
                };
                public_tail.id = PROXY_UPSTREAM_SESSION.to_owned();
                public_tail.remote_id = None;
                public_tail.workdir = proxy_workdir.clone();
                public_tail.status = SessionStatus::Idle;
                public_tail.body_seq = Some(1);
                public_tail.body_seq_epoch = Some("remote-epoch".to_owned());

                let (port, _, server) = spawn_remote_session_response_server(SessionResponse {
                    revision: 4,
                    session: public_tail,
                    server_instance_id: "remote-test-instance".to_owned(),
                });
                let (connection, _guard) = attach_test_remote_tunnel(
                    &turn.state,
                    &remote,
                    port,
                    Some(&proxy.session_id),
                    foreign_peer,
                );

                match check_kind {
                    OpenCheckKind::Carried => {
                        ordinary_launch_gate(&turn, &worktree, false);
                        assert_eq!(
                            turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                            None,
                            "{tag}"
                        );
                    }
                    OpenCheckKind::ActiveTurn => {
                        start_check_in(&turn, &worktree);
                        assert_eq!(check_overlap(&turn), (false, None), "{tag}");
                    }
                }

                let bridge_cmd = DeltaEvent::CommandUpdate {
                    revision: 3,
                    session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                    message_id: "cmd-write-t3".to_owned(),
                    message_index: 0,
                    message_count: 1,
                    command: "touch t3".to_owned(),
                    command_language: Some("shell".to_owned()),
                    output: "ok".to_owned(),
                    output_language: Some("text".to_owned()),
                    status: CommandStatus::Success,
                    preview: "touch t3".to_owned(),
                    session_mutation_stamp: None,
                    session_seq: Some(3),
                    body_seq_epoch: Some("remote-epoch".to_owned()),
                };
                let run_public_tail = || {
                    turn.state
                        .fetch_remote_session_tail_target(
                            &RemoteSessionTarget {
                                remote: remote.clone(),
                                remote_session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                                local_session_id: proxy.session_id.clone(),
                            },
                            20,
                            None,
                            None,
                            REMOTE_REQUEST_TIMEOUT,
                            None,
                            None,
                            None,
                        )
                        .unwrap();
                };
                let run_bridge_delta = || {
                    let result = turn.state.apply_remote_delta_event_for_bridge(
                        &remote,
                        &connection,
                        connection.writer_process().as_ref(),
                        bridge_cmd.clone(),
                    );
                    if tail_first {
                        // Public tail at rev 4 already advanced the session
                        // transcript watermark, so the rev 3 delta is dropped
                        // as stale, yet C1 still marks on receipt.
                        result.unwrap();
                    } else {
                        assert!(
                            result.is_err(),
                            "{tag}: sequence gap should fail delta apply before public tail"
                        );
                    }
                };

                if tail_first {
                    run_public_tail();
                    run_bridge_delta();
                } else {
                    run_bridge_delta();
                    run_public_tail();
                }
                crate::tests::join_test_server(server);

                match check_kind {
                    OpenCheckKind::Carried => assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                        expect_mark,
                        "{tag}"
                    ),
                    OpenCheckKind::ActiveTurn => {
                        assert_eq!(check_overlap(&turn).0, expect_mark, "{tag}")
                    }
                }
            }
        }
    }
}

#[test]
fn bounded_tail_hiding_in_place_command_update_marks_before_late_sse_drop() {
    use crate::tests::remote::{
        remote_command_message, remote_text_message, spawn_remote_session_response_server,
    };

    #[derive(Clone, Copy)]
    enum ScopeCase {
        SameWorktree,
        SiblingWorktree,
        ProvenForeignHost,
    }

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (label, case, expect_mark) in [
        ("same-worktree", ScopeCase::SameWorktree, true),
        ("sibling-worktree", ScopeCase::SiblingWorktree, false),
        ("proven-foreign", ScopeCase::ProvenForeignHost, false),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("{label}-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("overlap-t4-tail-inplace-{tag}"));
            let (proxy_workdir, foreign_peer) = match case {
                ScopeCase::SameWorktree => (reported_directory(&worktree), false),
                ScopeCase::SiblingWorktree => (
                    reported_directory(&sibling_worktree(
                        &turn,
                        &format!("overlap-t4-sibling-{tag}"),
                    )),
                    false,
                ),
                ScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            // Proxy has 2 messages: Command at index 0, Text at index 1.
            let mut tail = {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.session.messages = vec![
                    remote_command_message("cmd-0", "initial", ""),
                    remote_text_message("final-text", "done"),
                ]
                .into();
                record.session.messages_loaded = true;
                record.session.message_count = 2;
                record.message_start_index = 0;
                record.session.session_mutation_stamp = Some(10);
                record.apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
                record.session.clone()
            };
            // In-place CommandUpdate at index 0 leaves message_count == 2 while
            // advancing body_seq and session_mutation_stamp. `tail=1` returns
            // only index 1 (`final-text`), hiding index 0.
            tail.id = PROXY_UPSTREAM_SESSION.to_owned();
            tail.remote_id = None;
            tail.workdir = proxy_workdir.clone();
            tail.status = SessionStatus::Idle;
            tail.messages = vec![remote_text_message("final-text", "done")].into();
            tail.messages_loaded = false;
            tail.message_count = 2;
            tail.body_seq = Some(2);
            tail.body_seq_epoch = Some("remote-epoch".to_owned());
            tail.session_mutation_stamp = Some(11);

            let (port, _, server) = spawn_remote_session_response_server(SessionResponse {
                revision: 3,
                session: tail,
                server_instance_id: "remote-test-instance".to_owned(),
            });
            let (connection, _guard) = attach_test_remote_tunnel(
                &turn.state,
                &remote,
                port,
                Some(&proxy.session_id),
                foreign_peer,
            );

            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                    assert_eq!(check_overlap(&turn), (false, None), "{tag}");
                }
            }

            // Admit `tail=1` at revision 3: must mark immediately BEFORE any
            // late SSE CommandUpdate arrives.
            turn.state
                .fetch_remote_session_tail_target(
                    &RemoteSessionTarget {
                        remote: remote.clone(),
                        remote_session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                        local_session_id: proxy.session_id.clone(),
                    },
                    1,
                    None,
                    None,
                    REMOTE_REQUEST_TIMEOUT,
                    None,
                    None,
                    None,
                )
                .unwrap();
            crate::tests::join_test_server(server);

            match check_kind {
                OpenCheckKind::Carried => {
                    let fence = turn.record(|record| record.engram.carried_checks[0].fence.clone());
                    assert_eq!(
                        fence.is_some(),
                        expect_mark,
                        "{tag}: bounded tail hiding in-place update should mark before SSE: {fence:?}"
                    );
                    if expect_mark {
                        let fence = fence.unwrap();
                        assert!(
                            fence.contains(&proxy.session_id)
                                && fence.contains("transcript advanced")
                                && fence.contains("there"),
                            "{tag}: unexpected carried fence {fence}"
                        );
                    }
                }
                OpenCheckKind::ActiveTurn => {
                    let (overlapped, cause) = check_overlap(&turn);
                    assert_eq!(
                        overlapped, expect_mark,
                        "{tag}: bounded tail hiding in-place update should overlap before SSE: {cause:?}"
                    );
                }
            }

            // Late SSE CommandUpdate at index 0 (revision 2) is dropped as stale
            // against transcript watermark 3; final mark state must remain exact.
            let late_update = DeltaEvent::CommandUpdate {
                revision: 2,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-0".to_owned(),
                message_index: 0,
                message_count: 2,
                command: "initial && touch file".to_owned(),
                command_language: Some("shell".to_owned()),
                output: "done".to_owned(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
                preview: "done".to_owned(),
                session_mutation_stamp: Some(11),
                session_seq: Some(2),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            let mut recovery =
                RemoteEventStreamRecovery::with_writer_process(connection.writer_process());
            dispatch_remote_event_with_recovery_and_authority(
                &turn.state,
                &remote.id,
                Some((&remote, &connection)),
                "delta",
                &[serde_json::to_string(&late_update).unwrap()],
                &mut recovery,
            )
            .unwrap();

            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    expect_mark,
                    "{tag}"
                ),
                OpenCheckKind::ActiveTurn => {
                    assert_eq!(check_overlap(&turn).0, expect_mark, "{tag}")
                }
            }
        }
    }
}

#[test]
fn untracked_remote_session_delta_respects_foreign_peer_proof() {
    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for foreign_peer in [false, true] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("foreign-{foreign_peer}-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("overlap-c3-untracked-{tag}"));
            let proxy = active_proxy(&turn, FOREIGN_WORKDIR, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                    assert_eq!(check_overlap(&turn), (false, None), "{tag}");
                }
            }

            // Deliver a write-bearing delta for a remote session with NO local
            // proxy record yet. Apply fails with "not found", yet C1+C3 marks
            // every worktree unless proven direct foreign (C5 -> marks nothing).
            let untracked_cmd = DeltaEvent::CommandUpdate {
                revision: 5,
                session_id: "brand-new-untracked-session".to_owned(),
                message_id: "cmd-untracked".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch file".to_owned(),
                command_language: Some("shell".to_owned()),
                output: String::new(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Running,
                preview: "touch file".to_owned(),
                session_mutation_stamp: None,
                session_seq: Some(1),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            let result = turn.state.apply_remote_delta_event_for_bridge(
                &remote,
                &proxy.connection,
                proxy.connection.writer_process().as_ref(),
                untracked_cmd,
            );
            assert!(
                result.is_err(),
                "{tag}: untracked session delta should return not-found after receipt check"
            );

            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    !foreign_peer,
                    "{tag}"
                ),
                OpenCheckKind::ActiveTurn => {
                    assert_eq!(check_overlap(&turn).0, !foreign_peer, "{tag}")
                }
            }
            // 2a. An unprobed concrete workdir (`workdirs.paths` empty without
            // `with_unknown_paths()`) must fail closed as `InconclusiveProxy`
            // even when the SSH child has foreign-peer proof, so a skipped or
            // unfinished probe can never exempt a concrete path.
            let (turn_unprobed, worktree_unprobed) =
                ordinary_carried_turn(&format!("overlap-t10-unprobed-{tag}"));
            let proxy_unprobed = active_proxy(&turn_unprobed, FOREIGN_WORKDIR, foreign_peer);
            set_status(
                &turn_unprobed,
                &proxy_unprobed.session_id,
                SessionStatus::Idle,
            );
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn_unprobed, &worktree_unprobed, false);
                    assert_eq!(
                        turn_unprobed
                            .record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}: unprobed"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn_unprobed, &worktree_unprobed);
                    assert_eq!(
                        check_overlap(&turn_unprobed),
                        (false, None),
                        "{tag}: unprobed"
                    );
                }
            }
            let unprobed_workdirs = turn_unprobed.state.resolve_engram_remote_writer_workdirs(
                &proxy_unprobed.connection.config().id,
                std::iter::empty::<String>(),
                proxy_unprobed.connection.writer_process().as_ref(),
            );
            {
                let mut inner = turn_unprobed.state.inner.lock().unwrap();
                let proxy_index = inner
                    .find_session_index(&proxy_unprobed.session_id)
                    .unwrap();
                mark_engram_remote_writer(
                    &mut inner,
                    proxy_index,
                    &unprobed_workdirs,
                    EngramWriterAct::UnreportedCommand,
                );
            }
            match check_kind {
                OpenCheckKind::Carried => assert!(
                    turn_unprobed.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    "{tag}: unprobed concrete workdir must fence carried check"
                ),
                OpenCheckKind::ActiveTurn => assert!(
                    check_overlap(&turn_unprobed).0,
                    "{tag}: unprobed concrete workdir must overlap active check"
                ),
            }

            // 2b. Explicit unknown-path scope (`with_unknown_paths()`, e.g.
            // cached workdir belonged to another SSH child) carries the
            // observed connection so foreign proof still keeps credit while an
            // unproven connection marks every worktree.
            let (turn_unknown, worktree_unknown) =
                ordinary_carried_turn(&format!("overlap-t10-unknown-{tag}"));
            let proxy_unknown = active_proxy(&turn_unknown, FOREIGN_WORKDIR, foreign_peer);
            set_status(
                &turn_unknown,
                &proxy_unknown.session_id,
                SessionStatus::Idle,
            );
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn_unknown, &worktree_unknown, false);
                    assert_eq!(
                        turn_unknown.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}: unknown-paths"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn_unknown, &worktree_unknown);
                    assert_eq!(
                        check_overlap(&turn_unknown),
                        (false, None),
                        "{tag}: unknown-paths"
                    );
                }
            }
            let unknown_path_workdirs = turn_unknown
                .state
                .resolve_engram_remote_writer_workdirs(
                    &proxy_unknown.connection.config().id,
                    std::iter::empty::<String>(),
                    proxy_unknown.connection.writer_process().as_ref(),
                )
                .with_unknown_paths();
            {
                let mut inner = turn_unknown.state.inner.lock().unwrap();
                let proxy_index = inner.find_session_index(&proxy_unknown.session_id).unwrap();
                mark_engram_remote_writer(
                    &mut inner,
                    proxy_index,
                    &unknown_path_workdirs,
                    EngramWriterAct::UnreportedCommand,
                );
            }
            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn_unknown.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    !foreign_peer,
                    "{tag}: unknown-paths carried"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn_unknown).0,
                    !foreign_peer,
                    "{tag}: unknown-paths active"
                ),
            }
        }
    }
}

#[test]
fn retired_or_replaced_connection_observation_marks_nothing() {
    use crate::tests::remote::remote_command_message;

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    #[derive(Clone, Copy)]
    enum RetireKind {
        RetiredFlag,
        ReplacedRoute,
    }

    for (retire_label, retire_kind) in [
        ("retired-flag", RetireKind::RetiredFlag),
        ("replaced-route", RetireKind::ReplacedRoute),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("{retire_label}-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("overlap-t6-retired-{tag}"));
            let proxy = active_proxy(&turn, &reported_directory(&worktree), false);
            let old_remote = proxy.connection.config();
            let old_connection = proxy.connection.clone();
            let old_process = old_connection.writer_process();
            let old_lease = turn.state.remote_registry.connection(&old_remote).unwrap();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}"
                    );
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                    assert_eq!(check_overlap(&turn), (false, None), "{tag}");
                }
            }

            match retire_kind {
                RetireKind::RetiredFlag => {
                    old_connection.retired.store(true, Ordering::SeqCst);
                }
                RetireKind::ReplacedRoute => {
                    let mut updated_remote = old_remote.clone();
                    updated_remote.port = Some(2222);
                    let remotes = vec![RemoteConfig::local(), updated_remote];
                    turn.state.inner.lock().unwrap().preferences.remotes = remotes.clone();
                    turn.state.remote_registry.reconcile(&remotes);
                }
            }

            // 1. Write-bearing delta from retired/replaced connection marks nothing.
            let delta = DeltaEvent::CommandUpdate {
                revision: 4,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-retired".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch retired".to_owned(),
                command_language: Some("shell".to_owned()),
                output: "done".to_owned(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
                preview: "touch retired".to_owned(),
                session_mutation_stamp: None,
                session_seq: Some(1),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            assert!(
                turn.state
                    .apply_remote_delta_event_for_bridge(
                        &old_remote,
                        &old_connection,
                        old_process.as_ref(),
                        delta,
                    )
                    .is_err(),
                "{tag}: retired delta must be rejected"
            );

            // 2. Broad snapshot removing proxy from retired/replaced connection marks nothing.
            let removing_state = StateResponse {
                revision: 5,
                sessions: Vec::new(),
                orchestrators: Vec::new(),
                projects: Vec::new(),
                ..turn.state.snapshot()
            };
            assert!(
                turn.state
                    .apply_remote_state_snapshot_for_bridge(
                        &old_remote,
                        &old_connection,
                        old_process.as_ref(),
                        removing_state,
                        RemoteSnapshotApplyMode::GateBySnapshotRevision,
                    )
                    .is_err(),
                "{tag}: retired snapshot must be rejected"
            );

            // 3. Tail with fresh command from retired/replaced lease marks nothing.
            let mut tail_session = turn.record(|record| record.session.clone());
            tail_session.id = PROXY_UPSTREAM_SESSION.to_owned();
            tail_session.remote_id = None;
            tail_session.workdir = reported_directory(&worktree);
            tail_session.status = SessionStatus::Active;
            tail_session.messages = vec![remote_command_message(
                "cmd-tail-retired",
                "touch retired",
                "",
            )]
            .into();
            tail_session.messages_loaded = true;
            tail_session.message_count = 1;
            let tail_lease = old_lease.clone();
            assert!(
                turn.state
                    .fetch_remote_session_tail_target_with(
                        &RemoteSessionTarget {
                            remote: old_remote.clone(),
                            remote_session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                            local_session_id: proxy.session_id.clone(),
                        },
                        20,
                        None,
                        None,
                        Some(&old_remote),
                        Some(&old_connection),
                        None,
                        move |_, _| {
                            Ok((
                                SessionResponse {
                                    revision: 6,
                                    session: tail_session,
                                    server_instance_id: "remote-test-instance".to_owned(),
                                },
                                tail_lease,
                            ))
                        },
                    )
                    .is_err(),
                "{tag}: retired tail must be rejected"
            );

            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                    None,
                    "{tag}: retired/replaced observations must never fence carried checks"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn),
                    (false, None),
                    "{tag}: retired/replaced observations must never overlap active checks"
                ),
            }

            // Reverse order (C4a / T6): a mark admitted while the connection is
            // live stays after the connection is later retired or replaced.
            let (turn_after, worktree_after) =
                ordinary_carried_turn(&format!("overlap-t6-marked-then-retired-{tag}"));
            let proxy_after =
                active_proxy(&turn_after, &reported_directory(&worktree_after), false);
            let live_remote = proxy_after.connection.config();
            let live_conn = proxy_after.connection.clone();
            let live_proc = live_conn.writer_process();
            set_status(&turn_after, &proxy_after.session_id, SessionStatus::Idle);
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn_after, &worktree_after, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn_after, &worktree_after);
                }
            }
            let live_delta = DeltaEvent::CommandUpdate {
                revision: 4,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-before-retire".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch live".to_owned(),
                command_language: Some("shell".to_owned()),
                output: "done".to_owned(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
                preview: "touch live".to_owned(),
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            };
            turn_after
                .state
                .apply_remote_delta_event_for_bridge(
                    &live_remote,
                    &live_conn,
                    live_proc.as_ref(),
                    live_delta,
                )
                .unwrap();
            match retire_kind {
                RetireKind::RetiredFlag => {
                    live_conn.retired.store(true, Ordering::SeqCst);
                }
                RetireKind::ReplacedRoute => {
                    let mut updated_remote = live_remote.clone();
                    updated_remote.port = Some(2222);
                    let remotes = vec![RemoteConfig::local(), updated_remote];
                    turn_after.state.inner.lock().unwrap().preferences.remotes = remotes.clone();
                    turn_after.state.remote_registry.reconcile(&remotes);
                }
            }
            match check_kind {
                OpenCheckKind::Carried => assert!(
                    turn_after.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    "{tag}: retirement after an admitted mark must never undo carried fence"
                ),
                OpenCheckKind::ActiveTurn => assert!(
                    check_overlap(&turn_after).0,
                    "{tag}: retirement after an admitted mark must never undo active overlap"
                ),
            }
        }
    }
}

#[test]
fn lagged_summary_body_seq_advance_marks_once_and_covers_workdir_move() {
    #[derive(Clone, Copy)]
    enum ScopeCase {
        SameWorktree,
        SiblingWorktree,
        ProvenForeignHost,
    }

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (label, case, expect_mark) in [
        ("same-worktree", ScopeCase::SameWorktree, true),
        ("sibling-worktree", ScopeCase::SiblingWorktree, false),
        ("proven-foreign", ScopeCase::ProvenForeignHost, false),
    ] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("{label}-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("overlap-t7-summary-seq-{tag}"));
            let (proxy_workdir, foreign_peer) = match case {
                ScopeCase::SameWorktree => (reported_directory(&worktree), false),
                ScopeCase::SiblingWorktree => (
                    reported_directory(&sibling_worktree(
                        &turn,
                        &format!("overlap-t7-sibling-{tag}"),
                    )),
                    false,
                ),
                ScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            let writer_process = proxy.connection.writer_process();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            let mut summary = {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.session.message_count = 1;
                record.session.messages_loaded = false;
                record.apply_remote_body_sequence(Some(5), Some("epoch-1".to_owned()));
                AppState::wire_session_summary_from_record(&turn.state.server_instance_id, record)
            };
            summary.id = PROXY_UPSTREAM_SESSION.to_owned();
            summary.remote_id = None;
            summary.status = SessionStatus::Idle;
            summary.message_count = 1;
            summary.body_seq = Some(6);
            summary.body_seq_epoch = Some("epoch-1".to_owned());

            // Open first check: same-epoch body_seq 5 -> 6 marks once.
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                }
            }
            turn.state
                .apply_remote_state_snapshot_for_bridge(
                    &remote,
                    &proxy.connection,
                    writer_process.as_ref(),
                    StateResponse {
                        revision: 10,
                        sessions: vec![summary.clone()],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    expect_mark,
                    "{tag}: first body_seq 5->6 summary admission mismatch"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn).0,
                    expect_mark,
                    "{tag}: first body_seq 5->6 active overlap mismatch"
                ),
            }

            // Reset the open check's mark state and admit the SAME summary
            // (body_seq 6, epoch-1) at a higher snapshot revision: must NOT
            // mark again. Also test C2b: a different epoch (epoch-2, body_seq 9)
            // must NOT mark under this rule.
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let owner = inner.find_session_index(&turn.session_id).unwrap();
                for check in &mut inner.sessions[owner].engram.carried_checks {
                    check.fence = None;
                }
                for check in &mut inner.sessions[owner].engram.active_turn_checks {
                    check.overlapped = false;
                    check.overlap_cause = None;
                }
            }
            turn.state
                .apply_remote_state_snapshot_for_bridge(
                    &remote,
                    &proxy.connection,
                    writer_process.as_ref(),
                    StateResponse {
                        revision: 11,
                        sessions: vec![summary.clone()],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
            let mut other_epoch = summary.clone();
            other_epoch.body_seq = Some(9);
            other_epoch.body_seq_epoch = Some("epoch-2".to_owned());
            turn.state
                .apply_remote_state_snapshot_for_bridge(
                    &remote,
                    &proxy.connection,
                    writer_process.as_ref(),
                    StateResponse {
                        revision: 12,
                        sessions: vec![other_epoch],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                    None,
                    "{tag}: duplicate summary or epoch change must not mark"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn),
                    (false, None),
                    "{tag}: duplicate summary or epoch change must not overlap"
                ),
            }
        }
    }

    // C2a workdir-change rule: if a summary advances body_seq AND moves the
    // proxy from worktree A to worktree B, BOTH old scope A and new scope B are marked.
    for (target_label, check_in_old_a) in [("old-a", true), ("new-b", false)] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("{target_label}-{check_label}");
            let (turn, checked_worktree) = ordinary_carried_turn(&format!("t7m-{tag}"));
            let other_worktree = sibling_worktree(&turn, &format!("t7mb-{tag}"));
            let (start_workdir, moved_workdir) = if check_in_old_a {
                (
                    reported_directory(&checked_worktree),
                    reported_directory(&other_worktree),
                )
            } else {
                (
                    reported_directory(&other_worktree),
                    reported_directory(&checked_worktree),
                )
            };
            let proxy = active_proxy(&turn, &start_workdir, false);
            let remote = proxy.connection.config();
            let writer_process = proxy.connection.writer_process();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            let mut moved_summary = {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.session.message_count = 1;
                record.apply_remote_body_sequence(Some(2), Some("epoch-move".to_owned()));
                AppState::wire_session_summary_from_record(&turn.state.server_instance_id, record)
            };
            moved_summary.id = PROXY_UPSTREAM_SESSION.to_owned();
            moved_summary.remote_id = None;
            moved_summary.status = SessionStatus::Idle;
            moved_summary.workdir = moved_workdir;
            moved_summary.body_seq = Some(3);
            moved_summary.body_seq_epoch = Some("epoch-move".to_owned());

            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &checked_worktree, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &checked_worktree);
                }
            }
            turn.state
                .apply_remote_state_snapshot_for_bridge(
                    &remote,
                    &proxy.connection,
                    writer_process.as_ref(),
                    StateResponse {
                        revision: 20,
                        sessions: vec![moved_summary],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
            match check_kind {
                OpenCheckKind::Carried => assert!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    "{tag}: summary advancing body_seq while moving workdir A -> B must fence"
                ),
                OpenCheckKind::ActiveTurn => assert!(
                    check_overlap(&turn).0,
                    "{tag}: summary advancing body_seq while moving workdir A -> B must overlap"
                ),
            }
        }
    }
}

#[test]
fn write_bearing_delta_marks_before_failed_persist_retry() {
    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for foreign_peer in [false, true] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("foreign-{foreign_peer}-{check_label}");
            let (mut turn, worktree) =
                ordinary_carried_turn(&format!("overlap-t8-persist-retry-{tag}"));
            let proxy_workdir = if foreign_peer {
                FOREIGN_WORKDIR.to_owned()
            } else {
                reported_directory(&worktree)
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                }
            }

            // Force `retry_remote_delta_persist_if_dirty_locked` to fail by
            // shutting down the persist worker and pointing persistence_path at
            // a directory while `remote_delta_persist_dirty` is armed.
            turn.state.shutdown_persist_blocking();
            let failing_path = turn.root.join("failing-persist-dir");
            fs::create_dir_all(&failing_path).unwrap();
            turn.state.persistence_path = Arc::new(failing_path);
            turn.state.inner.lock().unwrap().remote_delta_persist_dirty = true;

            let cmd = DeltaEvent::CommandUpdate {
                revision: 5,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-persist-fail".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch persist-fail".to_owned(),
                command_language: Some("shell".to_owned()),
                output: String::new(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Running,
                preview: "touch persist-fail".to_owned(),
                session_mutation_stamp: None,
                session_seq: Some(1),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            let err = turn
                .state
                .apply_remote_delta_event_for_bridge(
                    &remote,
                    &proxy.connection,
                    proxy.connection.writer_process().as_ref(),
                    cmd,
                )
                .expect_err("dirty persist retry should fail");
            assert!(
                !format!("{err:#}").is_empty(),
                "{tag}: expected persist failure"
            );

            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    !foreign_peer,
                    "{tag}: write-bearing delta must mark before failed persist retry"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn).0,
                    !foreign_peer,
                    "{tag}: write-bearing delta must overlap before failed persist retry"
                ),
            }
        }
    }
}

#[test]
fn late_command_predating_proxy_workdir_move_marks_prior_worktree() {
    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for foreign_peer in [false, true] {
        for (check_label, check_kind) in [
            ("carried", OpenCheckKind::Carried),
            ("active-turn", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("foreign-{foreign_peer}-{check_label}");
            let (turn, worktree_a) =
                ordinary_carried_turn(&format!("overlap-t9-workdir-move-{tag}"));
            let worktree_b = sibling_worktree(&turn, &format!("overlap-t9-sibling-{tag}"));
            let initial_workdir = if foreign_peer {
                FOREIGN_WORKDIR.to_owned()
            } else {
                reported_directory(&worktree_a)
            };
            let moved_workdir = if foreign_peer {
                "/srv/other-foreign-repo".to_owned()
            } else {
                reported_directory(&worktree_b)
            };
            let proxy = active_proxy(&turn, &initial_workdir, foreign_peer);
            let remote = proxy.connection.config();
            let writer_process = proxy.connection.writer_process();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            // Admitted summary at revision 5 moves the proxy from A to B BEFORE
            // any check opens (so the move itself happens prior to the check).
            let mut moved_summary = {
                let inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                AppState::wire_session_summary_from_record(
                    &turn.state.server_instance_id,
                    &inner.sessions[index],
                )
            };
            moved_summary.id = PROXY_UPSTREAM_SESSION.to_owned();
            moved_summary.remote_id = None;
            moved_summary.status = SessionStatus::Idle;
            moved_summary.workdir = moved_workdir;
            turn.state
                .apply_remote_state_snapshot_for_bridge(
                    &remote,
                    &proxy.connection,
                    writer_process.as_ref(),
                    StateResponse {
                        revision: 5,
                        sessions: vec![moved_summary],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();

            // Open a check in A now that the proxy's current workdir is B.
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree_a, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree_a);
                }
            }

            // Deliver a late command delta from revision 4 (predating the rev-5
            // workdir move from A to B): it must NOT be narrowed to B; under C1c
            // + C3a it has unknown scope -> marks A when unproven, marks nothing
            // when proven direct foreign.
            let late_cmd_from_a = DeltaEvent::CommandUpdate {
                revision: 4,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-before-move".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch in-a".to_owned(),
                command_language: Some("shell".to_owned()),
                output: "ok".to_owned(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
                preview: "touch in-a".to_owned(),
                session_mutation_stamp: None,
                session_seq: Some(1),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            turn.state
                .apply_remote_delta_event_for_bridge(
                    &remote,
                    &proxy.connection,
                    writer_process.as_ref(),
                    late_cmd_from_a,
                )
                .unwrap();

            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    !foreign_peer,
                    "{tag}: late command predating move A->B must not narrow to B"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn).0,
                    !foreign_peer,
                    "{tag}: late command predating move A->B must not narrow active overlap to B"
                ),
            }
        }
    }
}

#[test]
fn retirement_before_vs_after_single_authority_section_controls_receipt_mark() {
    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (check_label, check_kind) in [
        ("carried", OpenCheckKind::Carried),
        ("active-turn", OpenCheckKind::ActiveTurn),
    ] {
        // 1. Retiring the connection after off-lock pre-probe but BEFORE the
        // single locked authority-and-mark critical section marks nothing.
        {
            let tag = format!("before-authority-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("r7-m1a-{check_label}"));
            let proxy = active_proxy(&turn, &reported_directory(&worktree), false);
            let remote = proxy.connection.config();
            let conn = proxy.connection.clone();
            let proc_handle = conn.writer_process();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                }
            }
            let conn_to_retire = conn.clone();
            turn.state
                .remote_registry
                .set_test_before_remote_delta_authority_check(move || {
                    conn_to_retire.retired.store(true, Ordering::SeqCst);
                });
            let cmd = DeltaEvent::CommandUpdate {
                revision: 4,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-retire-before-auth".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch before-auth".to_owned(),
                command_language: Some("shell".to_owned()),
                output: String::new(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Running,
                preview: "touch before-auth".to_owned(),
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            };
            assert!(
                turn.state
                    .apply_remote_delta_event_for_bridge(&remote, &conn, proc_handle.as_ref(), cmd)
                    .is_err(),
                "{tag}: retirement before authority section must reject frame"
            );
            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                    None,
                    "{tag}: retirement before authority section must mark nothing"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn),
                    (false, None),
                    "{tag}: retirement before authority section must not overlap"
                ),
            }
        }

        // 2. Retiring the connection AFTER the single authoritative critical
        // section (before hydration/apply) still preserves the receipt mark
        // taken atomically with the authority decision.
        {
            let tag = format!("after-authority-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("r7-m1b-{check_label}"));
            let proxy = active_proxy(&turn, &reported_directory(&worktree), false);
            let remote = proxy.connection.config();
            let conn = proxy.connection.clone();
            let proc_handle = conn.writer_process();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                inner.sessions[index].session.messages.clear();
                inner.sessions[index].session.messages_loaded = false;
            }
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                }
            }
            let conn_to_retire = conn.clone();
            turn.state
                .remote_registry
                .set_test_before_remote_delta_hydration_target(move || {
                    conn_to_retire.retired.store(true, Ordering::SeqCst);
                });
            let cmd = DeltaEvent::CommandUpdate {
                revision: 4,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "cmd-retire-after-auth".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "touch after-auth".to_owned(),
                command_language: Some("shell".to_owned()),
                output: String::new(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Running,
                preview: "touch after-auth".to_owned(),
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            };
            assert!(
                turn.state
                    .apply_remote_delta_event_for_bridge(&remote, &conn, proc_handle.as_ref(), cmd)
                    .is_err(),
                "{tag}: retirement before hydration must reject apply"
            );
            match check_kind {
                OpenCheckKind::Carried => assert!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    "{tag}: mark taken inside authority section must survive later retirement"
                ),
                OpenCheckKind::ActiveTurn => assert!(
                    check_overlap(&turn).0,
                    "{tag}: overlap taken inside authority section must survive later retirement"
                ),
            }
        }
    }
}

#[test]
fn check_boundary_missing_probe_result_retains_cached_local_and_inconclusive_scope() {
    for (miss_label, saturated) in [("saturated-slots", true), ("expired-batch", false)] {
        for (scope_label, cached_local) in [("local-worktree", true), ("inconclusive-proxy", false)]
        {
            let tag = format!("r15-{miss_label}-{scope_label}");
            let (turn, worktree) = ordinary_carried_turn(&tag);
            let root = engram_path_key(&worktree);
            let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
            let cached = if cached_local {
                EngramWriterWorkdir::Worktree(root.clone())
            } else {
                EngramWriterWorkdir::InconclusiveProxy
            };
            let uncached_proxy_id = {
                let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
                let other_id =
                    create_test_project_session(&turn.state, Agent::Codex, &project_id, &turn.root);
                let remote = proxy.connection.config();
                let writer_process = proxy.connection.writer_process();
                let mut inner = turn.state.inner.lock().unwrap();
                let proxy_idx = inner.find_session_index(&proxy.session_id).unwrap();
                inner.sessions[proxy_idx].engram.workdir_worktree =
                    Some((FOREIGN_WORKDIR.to_owned(), cached));
                let other_idx = inner.find_session_index(&other_id).unwrap();
                inner.sessions[other_idx].remote_id = Some(remote.id);
                inner.sessions[other_idx].remote_session_id = Some("remote-uncached".to_owned());
                inner.sessions[other_idx].session.remote_id =
                    inner.sessions[other_idx].remote_id.clone();
                inner.sessions[other_idx].session.workdir = "/remote/other-uncached".to_owned();
                inner.sessions[other_idx].session.status = SessionStatus::Active;
                inner.sessions[other_idx].engram.workdir_worktree = None;
                note_engram_remote_writer_process(
                    &mut inner.sessions[other_idx],
                    writer_process.as_ref(),
                );
                other_id
            };

            let check_idx = turn
                .state
                .inner
                .lock()
                .unwrap()
                .find_session_index(&turn.session_id)
                .unwrap();
            let probes = {
                let mut inner = turn.state.inner.lock().unwrap();
                engram_unresolved_writers(&mut inner, check_idx)
            };
            assert!(
                probes.len() >= 2,
                "{tag}: both active cached proxy and uncached proxy must be re-collected at check boundary"
            );

            // Drive the real bounded off-lock probe through either saturated
            // probe slots or an explicit expired batch deadline so it returns
            // no entry for either proxy workdir.
            let resolved = engram_resolve_writer_worktrees_with(
                probes,
                &turn.state.remote_registry,
                |paths| {
                    assert!(
                        paths.contains(FOREIGN_WORKDIR),
                        "{tag}: cached proxy workdir must be re-probed at check boundary"
                    );
                    if saturated {
                        probe_proxy_worktrees_with_deadline(
                            paths,
                            Arc::new(std::sync::atomic::AtomicUsize::new(MAX_PROXY_PATH_PROBES)),
                            |_| panic!("saturated probe pool must return empty immediately"),
                            || false,
                            |_| panic!("saturated probe pool must not invoke lookup"),
                        )
                    } else {
                        probe_proxy_worktrees_with_deadline(
                            paths,
                            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                            |_receiver| None,
                            || true,
                            |_| ProxyWorktree::Outside,
                        )
                    }
                },
            );

            let mut inner = turn.state.inner.lock().unwrap();
            engram_note_writer_worktrees(&mut inner, resolved);

            // Cached Worktree / InconclusiveProxy must survive the missing
            // probe result and keep withholding credit on the local worktree.
            let proxy_idx = inner.find_session_index(&proxy.session_id).unwrap();
            match inner.sessions[proxy_idx].engram.workdir_worktree.as_ref() {
                Some((path, EngramWriterWorkdir::Worktree(stored))) if cached_local => {
                    assert_eq!(path, FOREIGN_WORKDIR);
                    assert_eq!(stored, &root);
                }
                Some((path, EngramWriterWorkdir::InconclusiveProxy)) if !cached_local => {
                    assert_eq!(path, FOREIGN_WORKDIR);
                }
                other => {
                    panic!("{tag}: cached resolution was overwritten by missing probe: {other:?}")
                }
            }
            let cause = engram_other_writer_cause_cached(&mut inner, check_idx, &root);
            assert!(
                cause.is_some(),
                "{tag}: missing check-boundary probe must keep overlap conservative (got None)"
            );

            // The previously uncached proxy with a concrete reported workdir on
            // the same proven foreign peer must record `InconclusiveProxy`
            // (never `UnknownProxyScope`), so an unfinished probe cannot let
            // foreign-peer proof exempt a concrete path that might resolve locally.
            let other_idx = inner.find_session_index(&uncached_proxy_id).unwrap();
            assert!(
                matches!(
                    inner.sessions[other_idx].engram.workdir_worktree.as_ref(),
                    Some((_, EngramWriterWorkdir::InconclusiveProxy))
                ),
                "{tag}: uncached concrete proxy workdir on unfinished probe must record InconclusiveProxy"
            );
            // Make the cached proxy idle so only the uncached concrete-path
            // proxy on the proven foreign peer remains active, and assert
            // check-boundary overlap still withholds credit.
            inner.sessions[proxy_idx].session.status = SessionStatus::Idle;
            let uncached_cause = engram_other_writer_cause_cached(&mut inner, check_idx, &root);
            assert!(
                uncached_cause.is_some(),
                "{tag}: unfinished probe of uncached concrete proxy workdir must withhold ordinary check credit even with foreign-peer proof"
            );
            drop(inner);

            // Receipt marking with an unfinished probe of a concrete workdir
            // must also fence carried custody even under admitted foreign-peer
            // proof, whereas a genuinely unknown-workdir frame keeps the
            // foreign-peer exemption.
            ordinary_launch_gate(&turn, &worktree, false);
            let remote_id = proxy.connection.config().id;
            let writer_process = proxy.connection.writer_process();
            let mut expired_workdirs = turn.state.resolve_engram_remote_writer_workdirs_with(
                &remote_id,
                vec!["/remote/other-uncached".to_owned()],
                writer_process.as_ref(),
                |paths| {
                    if saturated {
                        probe_proxy_worktrees_with_deadline(
                            paths,
                            Arc::new(std::sync::atomic::AtomicUsize::new(MAX_PROXY_PATH_PROBES)),
                            |_| panic!("saturated probe pool must return empty immediately"),
                            || false,
                            |_| panic!("saturated probe pool must not invoke lookup"),
                        )
                    } else {
                        probe_proxy_worktrees_with_deadline(
                            paths,
                            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                            |_receiver| None,
                            || true,
                            |_| ProxyWorktree::Outside,
                        )
                    }
                },
            );
            expired_workdirs.set_admitted_foreign_proof(Some(true));
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let other_idx = inner.find_session_index(&uncached_proxy_id).unwrap();
                // Genuinely unknown-workdir act still uses foreign-peer exemption.
                mark_engram_remote_writer_unknown_scope(
                    &mut inner,
                    other_idx,
                    &expired_workdirs,
                    EngramWriterAct::Edit,
                );
            }
            assert!(
                turn.record(|record| record.engram.carried_checks[0].fence.is_none()),
                "{tag}: genuinely unknown-workdir act on proven foreign peer must stay exempted"
            );
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let other_idx = inner.find_session_index(&uncached_proxy_id).unwrap();
                mark_engram_remote_writer(
                    &mut inner,
                    other_idx,
                    &expired_workdirs,
                    EngramWriterAct::Edit,
                );
            }
            assert!(
                turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                "{tag}: unfinished probe of concrete proxy workdir must fence carried custody even with foreign-peer proof"
            );
        }
    }
}
