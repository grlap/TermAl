use super::*;

#[test]
fn live_foreign_child_receipt_keeps_credit_when_proxy_metadata_is_from_older_child() {
    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    #[derive(Clone, Copy)]
    enum PriorMeta {
        NoRecordedChild,
        DifferentPriorChild,
    }

    #[derive(Clone, Copy)]
    enum OlderWorkdirKind {
        ForeignPath,
        LocalCentralCheckout,
    }

    for foreign_peer in [true, false] {
        for (dir_label, older_dir_kind) in [
            ("fgn", OlderWorkdirKind::ForeignPath),
            ("loc", OlderWorkdirKind::LocalCentralCheckout),
        ] {
            for (meta_label, prior_meta) in [
                ("none", PriorMeta::NoRecordedChild),
                ("older", PriorMeta::DifferentPriorChild),
            ] {
                for (check_label, check_kind) in [
                    ("c", OpenCheckKind::Carried),
                    ("a", OpenCheckKind::ActiveTurn),
                ] {
                    let tag = format!("{foreign_peer}-{dir_label}-{meta_label}-{check_label}");
                    let (turn, worktree) = ordinary_carried_turn(&format!("r8-m1-{tag}"));
                    let cached_workdir = match older_dir_kind {
                        OlderWorkdirKind::ForeignPath => FOREIGN_WORKDIR.to_owned(),
                        OlderWorkdirKind::LocalCentralCheckout => reported_directory(&worktree),
                    };
                    let proxy = active_proxy(&turn, &cached_workdir, foreign_peer);
                    let remote = proxy.connection.config();
                    set_status(&turn, &proxy.session_id, SessionStatus::Idle);
                    {
                        let mut inner = turn.state.inner.lock().unwrap();
                        let index = inner.find_session_index(&proxy.session_id).unwrap();
                        let stale_proc = match prior_meta {
                            PriorMeta::NoRecordedChild => None,
                            PriorMeta::DifferentPriorChild => Some(Arc::new(())),
                        };
                        note_engram_remote_writer_process(
                            &mut inner.sessions[index],
                            stale_proc.as_ref(),
                        );
                    }
                    match check_kind {
                        OpenCheckKind::Carried => {
                            ordinary_launch_gate(&turn, &worktree, false);
                        }
                        OpenCheckKind::ActiveTurn => {
                            start_check_in(&turn, &worktree);
                        }
                    }
                    let cmd = DeltaEvent::CommandUpdate {
                        revision: 4,
                        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                        message_id: "cmd-live-foreign".to_owned(),
                        message_index: 0,
                        message_count: 1,
                        command: "touch live-foreign".to_owned(),
                        command_language: Some("shell".to_owned()),
                        output: String::new(),
                        output_language: Some("text".to_owned()),
                        status: CommandStatus::Running,
                        preview: "touch live-foreign".to_owned(),
                        session_mutation_stamp: None,
                        session_seq: None,
                        body_seq_epoch: None,
                    };
                    turn.state
                        .apply_remote_delta_event_for_bridge(
                            &remote,
                            &proxy.connection,
                            proxy.connection.writer_process().as_ref(),
                            cmd,
                        )
                        .unwrap();
                    match check_kind {
                        OpenCheckKind::Carried => assert_eq!(
                            turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                            !foreign_peer,
                            "{tag}: live foreign child must keep credit despite older proxy metadata"
                        ),
                        OpenCheckKind::ActiveTurn => assert_eq!(
                            check_overlap(&turn).0,
                            !foreign_peer,
                            "{tag}: live foreign child must keep credit despite older proxy metadata"
                        ),
                    }
                }
            }
        }
    }
}

#[test]
fn same_count_text_replace_with_sequence_gap_marks_on_receipt_before_failure() {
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
        ("same", ScopeCase::SameWorktree, true),
        ("sib", ScopeCase::SiblingWorktree, false),
        ("fgn", ScopeCase::ProvenForeignHost, false),
    ] {
        for (check_label, check_kind) in [
            ("c", OpenCheckKind::Carried),
            ("a", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("{label}-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("r7-m3-{tag}"));
            let (proxy_workdir, foreign_peer) = match case {
                ScopeCase::SameWorktree => (reported_directory(&worktree), false),
                ScopeCase::SiblingWorktree => (
                    reported_directory(&sibling_worktree(&turn, &format!("r7-m3s-{tag}"))),
                    false,
                ),
                ScopeCase::ProvenForeignHost => (FOREIGN_WORKDIR.to_owned(), true),
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.session.messages = vec![remote_text_message("m0", "before")].into();
                record.session.messages_loaded = true;
                record.session.message_count = 1;
                record.message_start_index = 0;
                record.apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
            }
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                }
            }
            // Same message_count (1) and same epoch, but sequence jumps 1 -> 3
            // (exposing a skipped in-place update at sequence 2). Apply fails
            // on sequence discontinuity; receipt mark must already be applied.
            let text_replace_gap = DeltaEvent::TextReplace {
                revision: 5,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "m0".to_owned(),
                message_index: 0,
                message_count: 1,
                text: "after".to_owned(),
                preview: Some("after".to_owned()),
                session_mutation_stamp: None,
                session_seq: Some(3),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            let err = turn
                .state
                .apply_remote_delta_event_for_bridge(
                    &remote,
                    &proxy.connection,
                    proxy.connection.writer_process().as_ref(),
                    text_replace_gap,
                )
                .expect_err("sequence gap 1 -> 3 must fail delta apply");
            assert!(
                format!("{err:#}").contains("remote body sequence discontinuity"),
                "{tag}: {err:#}"
            );
            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    expect_mark,
                    "{tag}: same-count sequence-gap TextReplace must mark on receipt"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn).0,
                    expect_mark,
                    "{tag}: same-count sequence-gap TextReplace must overlap on receipt"
                ),
            }
        }
    }
}

#[test]
fn older_broad_summary_after_newer_tail_preserves_sequence_and_workdir() {
    use crate::tests::remote::{remote_text_message, spawn_remote_session_response_server};

    #[derive(Clone, Copy)]
    enum OpenCheckKind {
        Carried,
        ActiveTurn,
    }

    for (check_label, check_kind) in [
        ("c", OpenCheckKind::Carried),
        ("a", OpenCheckKind::ActiveTurn),
    ] {
        let tag = format!("tail-before-summary-{check_label}");
        let (turn, worktree_a) = ordinary_carried_turn(&format!("r7-m4-{check_label}"));
        let worktree_b = sibling_worktree(&turn, &format!("r7-m4b-{check_label}"));
        let proxy = active_proxy(&turn, &reported_directory(&worktree_a), false);
        let remote = proxy.connection.config();
        set_status(&turn, &proxy.session_id, SessionStatus::Idle);

        // 1. Accept newer tail at revision 20 with body_seq 10 in workdir B.
        let mut newer_tail = turn.record(|record| record.session.clone());
        newer_tail.id = PROXY_UPSTREAM_SESSION.to_owned();
        newer_tail.remote_id = None;
        newer_tail.workdir = reported_directory(&worktree_b);
        newer_tail.status = SessionStatus::Idle;
        newer_tail.messages = vec![remote_text_message("m0", "tail-b")].into();
        newer_tail.messages_loaded = true;
        newer_tail.message_count = 1;
        newer_tail.body_seq = Some(10);
        newer_tail.body_seq_epoch = Some("epoch-tail".to_owned());
        let (port, _, server) = spawn_remote_session_response_server(SessionResponse {
            revision: 20,
            session: newer_tail.clone(),
            server_instance_id: "remote-test-instance".to_owned(),
        });
        let (connection, _guard) =
            attach_test_remote_tunnel(&turn.state, &remote, port, Some(&proxy.session_id), false);
        let writer_process = connection.writer_process();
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
        crate::tests::join_test_server(server);

        // 2. Admit delayed older broad summary at revision 15 (body_seq 8, workdir A).
        let mut older_summary = crate::tests::test_state_session_summary_from_session(&newer_tail);
        older_summary.workdir = reported_directory(&worktree_a);
        older_summary.body_seq = Some(8);
        older_summary.body_seq_epoch = Some("epoch-tail".to_owned());
        turn.state
            .apply_remote_state_snapshot_for_bridge(
                &remote,
                &connection,
                writer_process.as_ref(),
                StateResponse {
                    revision: 15,
                    sessions: vec![older_summary],
                    orchestrators: Vec::new(),
                    projects: Vec::new(),
                    ..turn.state.snapshot()
                },
                RemoteSnapshotApplyMode::GateBySnapshotRevision,
            )
            .unwrap();

        {
            let inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy.session_id).unwrap();
            let record = &inner.sessions[index];
            assert_eq!(
                record.session.workdir,
                reported_directory(&worktree_b),
                "{tag}: older summary must not regress workdir B -> A"
            );
            assert_eq!(
                record.session.body_seq,
                Some(10),
                "{tag}: older summary must not regress body_seq 10 -> 8"
            );
            assert_eq!(
                record.body_sequence.remote_applied,
                Some(10),
                "{tag}: older summary must not clear applied sequence 10"
            );
        }

        // 3. Open check in A: a command at rev 21 (after rev 20 in B) and an
        // unchanged summary at rev 22 (body_seq 10, workdir B) must NOT mark A.
        match check_kind {
            OpenCheckKind::Carried => {
                ordinary_launch_gate(&turn, &worktree_a, false);
            }
            OpenCheckKind::ActiveTurn => {
                start_check_in(&turn, &worktree_a);
            }
        }
        let cmd_in_b = DeltaEvent::CommandUpdate {
            revision: 21,
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            message_id: "cmd-in-b".to_owned(),
            message_index: 0,
            message_count: 1,
            command: "touch b".to_owned(),
            command_language: Some("shell".to_owned()),
            output: "ok".to_owned(),
            output_language: Some("text".to_owned()),
            status: CommandStatus::Success,
            preview: "touch b".to_owned(),
            session_mutation_stamp: None,
            session_seq: Some(11),
            body_seq_epoch: Some("epoch-tail".to_owned()),
        };
        let _ = turn.state.apply_remote_delta_event_for_bridge(
            &remote,
            &connection,
            writer_process.as_ref(),
            cmd_in_b,
        );
        let unchanged_summary = crate::tests::test_state_session_summary_from_session(&newer_tail);
        turn.state
            .apply_remote_state_snapshot_for_bridge(
                &remote,
                &connection,
                writer_process.as_ref(),
                StateResponse {
                    revision: 22,
                    sessions: vec![unchanged_summary],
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
                "{tag}: check in A must stay unmarked after newer tail in B + older summary"
            ),
            OpenCheckKind::ActiveTurn => assert_eq!(
                check_overlap(&turn),
                (false, None),
                "{tag}: active check in A must stay un-overlapped after newer tail in B + older summary"
            ),
        }
    }
}

#[test]
fn engram_association_reset_preserves_remote_workdir_changed_revision() {
    let (turn, worktree_a) = ordinary_carried_turn("r7-l1-reset-rev");
    let worktree_b = sibling_worktree(&turn, "r7-l1b-reset-rev");
    let proxy = active_proxy(&turn, &reported_directory(&worktree_a), false);
    let remote = proxy.connection.config();
    let writer_process = proxy.connection.writer_process();
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);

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
    moved_summary.workdir = reported_directory(&worktree_b);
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

    // Reset Engram associations on the proxy (as a project Engram settings edit
    // does) and confirm `remote_workdir_changed_revision` survives so a late
    // rev-4 command still marks an open check in A.
    turn.state
        .test_reset_engram_session_associations(std::slice::from_ref(&proxy.session_id));
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        assert_eq!(
            inner.sessions[index].engram.remote_workdir_changed_revision,
            Some(5)
        );
    }

    ordinary_launch_gate(&turn, &worktree_a, false);
    let late_cmd = DeltaEvent::CommandUpdate {
        revision: 4,
        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
        message_id: "cmd-after-reset".to_owned(),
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
            late_cmd,
        )
        .unwrap();
    assert!(
        turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
        "late command predating rev-5 move must still fence check in A after association reset"
    );
}

#[test]
fn unmaterialized_full_tail_with_same_epoch_body_seq_advance_marks_command_update() {
    use crate::tests::remote::{remote_command_message, spawn_remote_session_response_server};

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

    for (scope_label, scope_case) in [
        ("same", ScopeCase::SameWorktree),
        ("sib", ScopeCase::SiblingWorktree),
        ("fgn", ScopeCase::ProvenForeignHost),
    ] {
        for seq_advances in [true, false] {
            for (check_label, check_kind) in [
                ("c", OpenCheckKind::Carried),
                ("a", OpenCheckKind::ActiveTurn),
            ] {
                let tag = format!("unmat-{scope_label}-{seq_advances}-{check_label}");
                let (turn, worktree) = ordinary_carried_turn(&format!("r8-m3-{tag}"));
                let sibling = matches!(scope_case, ScopeCase::SiblingWorktree)
                    .then(|| sibling_worktree(&turn, &format!("r8-m3s-{tag}")));
                let foreign_peer = matches!(scope_case, ScopeCase::ProvenForeignHost);
                let proxy_workdir = match scope_case {
                    ScopeCase::SameWorktree => reported_directory(&worktree),
                    ScopeCase::SiblingWorktree => reported_directory(sibling.as_ref().unwrap()),
                    ScopeCase::ProvenForeignHost => FOREIGN_WORKDIR.to_owned(),
                };
                let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
                let remote = proxy.connection.config();
                set_status(&turn, &proxy.session_id, SessionStatus::Idle);

                // Seed an idle metadata-only proxy with count=1, unmaterialized
                // messages (message_start_index=1, messages=[]), and body_seq=4.
                {
                    let mut inner = turn.state.inner.lock().unwrap();
                    let index = inner.find_session_index(&proxy.session_id).unwrap();
                    let record = &mut inner.sessions[index];
                    record.session.messages.clear();
                    record.session.message_count = 1;
                    record.message_start_index = 1;
                    record.session.messages_loaded = false;
                    record.apply_remote_body_sequence(Some(4), Some("epoch-unmat".to_owned()));
                }

                let mut tail_session = turn.record(|record| record.session.clone());
                tail_session.id = PROXY_UPSTREAM_SESSION.to_owned();
                tail_session.remote_id = None;
                tail_session.workdir = proxy_workdir.clone();
                tail_session.status = SessionStatus::Idle;
                tail_session.messages =
                    vec![remote_command_message("cmd-0", "touch updated", "done")].into();
                tail_session.message_count = 1;
                tail_session.messages_loaded = true;
                tail_session.body_seq = Some(if seq_advances { 5 } else { 4 });
                tail_session.body_seq_epoch = Some("epoch-unmat".to_owned());

                let (port, _, server) = spawn_remote_session_response_server(SessionResponse {
                    revision: 12,
                    session: tail_session,
                    server_instance_id: "remote-test-instance".to_owned(),
                });
                let (_connection, _guard) = attach_test_remote_tunnel(
                    &turn.state,
                    &remote,
                    port,
                    Some(&proxy.session_id),
                    foreign_peer,
                );

                match check_kind {
                    OpenCheckKind::Carried => {
                        ordinary_launch_gate(&turn, &worktree, false);
                    }
                    OpenCheckKind::ActiveTurn => {
                        start_check_in(&turn, &worktree);
                    }
                }

                // Public full tail (start=0, count=1) arrives before any delta.
                turn.state
                    .fetch_remote_session_tail_target(
                        &RemoteSessionTarget {
                            remote: remote.clone(),
                            remote_session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                            local_session_id: proxy.session_id.clone(),
                        },
                        10,
                        None,
                        None,
                        REMOTE_REQUEST_TIMEOUT,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                crate::tests::join_test_server(server);

                let expect_mark = matches!(scope_case, ScopeCase::SameWorktree) && seq_advances;
                match check_kind {
                    OpenCheckKind::Carried => assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                        expect_mark,
                        "{tag}: unexpected carried fence"
                    ),
                    OpenCheckKind::ActiveTurn => assert_eq!(
                        check_overlap(&turn).0,
                        expect_mark,
                        "{tag}: unexpected active overlap"
                    ),
                }
            }
        }
    }
}

#[test]
fn remote_workdir_changed_revision_resets_across_upstream_restart_continuity() {
    let (turn, worktree_a) = ordinary_carried_turn("r8-m4-restart-a");
    let worktree_b = sibling_worktree(&turn, "r8-m4-restart-b");
    let worktree_c = sibling_worktree(&turn, "r8-m4-restart-c");
    let proxy = active_proxy(&turn, &reported_directory(&worktree_a), false);
    let remote = proxy.connection.config();
    let writer_process = proxy.connection.writer_process();
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);

    let make_summary = |workdir: &std::path::Path| {
        let mut summary = {
            let inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy.session_id).unwrap();
            AppState::wire_session_summary_from_record(
                &turn.state.server_instance_id,
                &inner.sessions[index],
            )
        };
        summary.id = PROXY_UPSTREAM_SESSION.to_owned();
        summary.remote_id = None;
        summary.status = SessionStatus::Idle;
        summary.workdir = reported_directory(workdir);
        summary
    };

    // 1. Move proxy A -> B at high upstream revision 50 before restart.
    turn.state
        .apply_remote_state_snapshot_for_bridge(
            &remote,
            &proxy.connection,
            writer_process.as_ref(),
            StateResponse {
                revision: 50,
                sessions: vec![make_summary(&worktree_b)],
                orchestrators: Vec::new(),
                projects: Vec::new(),
                ..turn.state.snapshot()
            },
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
        .unwrap();
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        assert_eq!(
            inner.sessions[index].engram.remote_workdir_changed_revision,
            Some(50)
        );
    }

    // 2. Upstream restarts and revisions reset to 0: continuity cleanup clears
    // the old revision baseline until the first admitted snapshot reestablishes it.
    turn.state.clear_remote_applied_revision(&remote.id);
    turn.state
        .apply_remote_state_snapshot_for_bridge(
            &remote,
            &proxy.connection,
            writer_process.as_ref(),
            StateResponse {
                revision: 1,
                sessions: vec![make_summary(&worktree_b)],
                orchestrators: Vec::new(),
                projects: Vec::new(),
                ..turn.state.snapshot()
            },
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
        .unwrap();
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        assert_eq!(
            inner.sessions[index].engram.remote_workdir_changed_revision,
            Some(1)
        );
    }

    // 3. Open check in central worktree A: a fresh command at rev 2 (sibling B)
    // must NOT be misclassified as predating old rev 50.
    ordinary_launch_gate(&turn, &worktree_a, false);
    let post_restart_cmd = DeltaEvent::CommandUpdate {
        revision: 2,
        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
        message_id: "cmd-post-restart".to_owned(),
        message_index: 0,
        message_count: 1,
        command: "touch in-b".to_owned(),
        command_language: Some("shell".to_owned()),
        output: "ok".to_owned(),
        output_language: Some("text".to_owned()),
        status: CommandStatus::Success,
        preview: "touch in-b".to_owned(),
        session_mutation_stamp: None,
        session_seq: None,
        body_seq_epoch: None,
    };
    turn.state
        .apply_remote_delta_event_for_bridge(
            &remote,
            &proxy.connection,
            writer_process.as_ref(),
            post_restart_cmd,
        )
        .unwrap();
    assert_eq!(
        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
        None,
        "post-restart command in confirmed sibling B must not fence central worktree A"
    );

    // 4. A new move B -> C at rev 5 updates the new continuity baseline to 5
    // (not stale 50), so a late rev-3 frame predating rev 5 still marks A.
    turn.state
        .apply_remote_state_snapshot_for_bridge(
            &remote,
            &proxy.connection,
            writer_process.as_ref(),
            StateResponse {
                revision: 5,
                sessions: vec![make_summary(&worktree_c)],
                orchestrators: Vec::new(),
                projects: Vec::new(),
                ..turn.state.snapshot()
            },
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
        .unwrap();
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        assert_eq!(
            inner.sessions[index].engram.remote_workdir_changed_revision,
            Some(5)
        );
    }
    let late_before_move_c = DeltaEvent::CommandUpdate {
        revision: 3,
        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
        message_id: "cmd-before-c".to_owned(),
        message_index: 1,
        message_count: 2,
        command: "touch late".to_owned(),
        command_language: Some("shell".to_owned()),
        output: "ok".to_owned(),
        output_language: Some("text".to_owned()),
        status: CommandStatus::Success,
        preview: "touch late".to_owned(),
        session_mutation_stamp: None,
        session_seq: None,
        body_seq_epoch: None,
    };
    let _ = turn.state.apply_remote_delta_event_for_bridge(
        &remote,
        &proxy.connection,
        writer_process.as_ref(),
        late_before_move_c,
    );
    assert!(
        turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
        "late command predating rev-5 move in new continuity must fence open check in A"
    );
}

#[test]
fn writer_process_lookup_survives_process_lock_and_orchestrator_delta_notes_child() {
    let (turn, worktree) = ordinary_carried_turn("r8-l1l2-proc");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    let remote = proxy.connection.config();
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);

    // M1 / L1: holding the long-lived `process` mutex (as `ensure_available`
    // does across a retry health request) must not cause `writer_process()` to
    // drop to `None` OR cause `proves_writer_elsewhere` to withhold credit on a
    // write-bearing delta from the live proven-foreign child.
    let expected_proc = proxy.connection.writer_process().expect("live child");
    ordinary_launch_gate(&turn, &worktree, false);
    {
        let _held_process_lock = proxy.connection.test_lock_process();
        let observed = proxy
            .connection
            .writer_process()
            .expect("writer_process must not drop under process-mutex contention");
        assert!(Arc::ptr_eq(&observed, &expected_proc));
        let cmd_while_locked = DeltaEvent::CommandUpdate {
            revision: 1,
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            message_id: "cmd-under-process-lock".to_owned(),
            message_index: 0,
            message_count: 1,
            command: "touch elsewhere".to_owned(),
            command_language: Some("shell".to_owned()),
            output: "ok".to_owned(),
            output_language: Some("text".to_owned()),
            status: CommandStatus::Success,
            preview: "touch elsewhere".to_owned(),
            session_mutation_stamp: None,
            session_seq: None,
            body_seq_epoch: None,
        };
        turn.state
            .apply_remote_delta_event_for_bridge(
                &remote,
                &proxy.connection,
                Some(&expected_proc),
                cmd_while_locked,
            )
            .unwrap();
        assert_eq!(
            turn.record(|record| record.engram.carried_checks[0].fence.clone()),
            None,
            "proven-foreign child must preserve central check credit while process mutex is held"
        );
    }

    // L2: `OrchestratorsUpdated` creating a brand-new active proxy record on a
    // proven-foreign connection must note `writer_process` so check boundaries
    // keep central credit.
    let (turn2, worktree2) = ordinary_carried_turn("r8-l2-orch-proc");
    let proxy2 = active_proxy(&turn2, FOREIGN_WORKDIR, true);
    let remote2 = proxy2.connection.config();
    set_status(&turn2, &proxy2.session_id, SessionStatus::Idle);
    let expected_proc2 = proxy2.connection.writer_process().expect("live child");
    let _local_project_id = create_test_remote_project(
        &turn2.state,
        &remote2,
        FOREIGN_WORKDIR,
        "Remote Orch Project",
        "remote-orch-proj",
    );
    let mut orch_state = sample_remote_orchestrator_state(
        "remote-orch-proj",
        FOREIGN_WORKDIR,
        2,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response();
    for session in &mut orch_state.sessions {
        session.status = SessionStatus::Active;
    }
    let orch_session_id = orch_state.sessions[0].id.clone();
    let delta = DeltaEvent::OrchestratorsUpdated {
        revision: 2,
        orchestrators: orch_state.orchestrators,
        sessions: orch_state.sessions,
    };
    turn2
        .state
        .apply_remote_delta_event_for_bridge(
            &remote2,
            &proxy2.connection,
            Some(&expected_proc2),
            delta,
        )
        .unwrap();

    {
        let inner = turn2.state.inner.lock().unwrap();
        let index = inner
            .find_remote_session_index(&remote2.id, &orch_session_id)
            .expect("orchestrator delta should create the proxy session");
        let recorded = inner.sessions[index]
            .engram
            .remote_writer_process
            .as_ref()
            .expect("new orchestrator proxy must record observing writer_process");
        assert!(Arc::ptr_eq(recorded, &expected_proc2));
    }

    start_check_in(&turn2, &worktree2);
    assert_eq!(
        check_overlap(&turn2),
        (false, None),
        "proven-foreign active proxy created by OrchestratorsUpdated must keep central credit"
    );
}

#[test]
fn snapshot_and_tail_from_replaced_child_are_rejected_without_marking() {
    use crate::tests::remote::remote_command_message;

    #[derive(Clone, Copy)]
    enum AdmissionPath {
        BridgeSnapshot,
        RequestSnapshot,
        InFlightTail,
    }

    for (path_label, path) in [
        ("bridge-snap", AdmissionPath::BridgeSnapshot),
        ("req-snap", AdmissionPath::RequestSnapshot),
        ("tail", AdmissionPath::InFlightTail),
    ] {
        for initial_foreign in [true, false] {
            let tag = format!("{path_label}-fgn-{initial_foreign}");
            let (turn, worktree) = ordinary_carried_turn(&format!("r9-m2-{tag}"));
            let proxy = active_proxy(&turn, FOREIGN_WORKDIR, initial_foreign);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            match path {
                AdmissionPath::BridgeSnapshot | AdmissionPath::RequestSnapshot => {
                    let old_child = proxy.connection.writer_process().unwrap();
                    let old_lease = turn.state.remote_registry.connection(&remote).unwrap();
                    ordinary_launch_gate(&turn, &worktree, false);

                    // Replace child A with child B on the SAME still-current
                    // RemoteConnection (route NOT retired).
                    proxy.connection.disconnect();
                    proxy
                        .connection
                        .set_test_process(Some(test_remote_process_handle(true)));

                    let mut write_summary = {
                        let inner = turn.state.inner.lock().unwrap();
                        let index = inner.find_session_index(&proxy.session_id).unwrap();
                        AppState::wire_session_summary_from_record(
                            &turn.state.server_instance_id,
                            &inner.sessions[index],
                        )
                    };
                    write_summary.id = PROXY_UPSTREAM_SESSION.to_owned();
                    write_summary.remote_id = None;
                    write_summary.status = SessionStatus::Active;
                    write_summary.message_count = 2;
                    let snapshot = StateResponse {
                        revision: 7,
                        sessions: vec![write_summary],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    };

                    let res = match path {
                        AdmissionPath::BridgeSnapshot => {
                            turn.state.apply_remote_state_snapshot_for_bridge(
                                &remote,
                                &proxy.connection,
                                Some(&old_child),
                                snapshot,
                                RemoteSnapshotApplyMode::GateBySnapshotRevision,
                            )
                        }
                        AdmissionPath::RequestSnapshot => {
                            turn.state.apply_remote_state_snapshot_for_request(
                                &old_lease,
                                snapshot,
                                RemoteSnapshotApplyMode::GateBySnapshotRevision,
                            )
                        }
                        AdmissionPath::InFlightTail => unreachable!(),
                    };
                    assert!(
                        res.is_err(),
                        "{tag}: buffered snapshot from replaced child must be rejected"
                    );
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}: rejected snapshot from replaced child must not mark open check"
                    );
                    let status = {
                        let inner = turn.state.inner.lock().unwrap();
                        let index = inner.find_session_index(&proxy.session_id).unwrap();
                        inner.sessions[index].session.status
                    };
                    assert_eq!(
                        status,
                        SessionStatus::Idle,
                        "{tag}: rejected snapshot must not mutate proxy status"
                    );
                }
                AdmissionPath::InFlightTail => {
                    let mut tail_session = turn.record(|record| record.session.clone());
                    tail_session.id = PROXY_UPSTREAM_SESSION.to_owned();
                    tail_session.remote_id = None;
                    tail_session.workdir = FOREIGN_WORKDIR.to_owned();
                    tail_session.status = SessionStatus::Active;
                    tail_session.messages =
                        vec![remote_command_message("cmd-stale-tail", "touch x", "")].into();
                    tail_session.message_count = 1;
                    tail_session.messages_loaded = true;
                    let response_body = serde_json::to_string(&SessionResponse {
                        revision: 9,
                        session: tail_session,
                        server_instance_id: "remote-test-instance".to_owned(),
                    })
                    .unwrap();

                    let (req_seen_tx, req_seen_rx) = std::sync::mpsc::channel();
                    let (release_tx, release_rx) = std::sync::mpsc::channel();
                    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                    let port = listener.local_addr().unwrap().port();
                    let server = std::thread::spawn(move || {
                        loop {
                            let mut stream =
                                accept_test_connection(&listener, "stale tail test listener");
                            let req = read_test_http_request(&mut stream);
                            if req.request_line.starts_with("GET /api/health ") {
                                write_test_http_response_peer_may_abandon(
                                    &mut stream,
                                    StatusCode::OK,
                                    "application/json",
                                    r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                                );
                                continue;
                            }
                            req_seen_tx.send(()).unwrap();
                            release_rx.recv_timeout(TEST_PHASE_DEADLOCK_GUARD).unwrap();
                            write_test_http_response(
                                &mut stream,
                                StatusCode::OK,
                                "application/json",
                                &response_body,
                            );
                            break;
                        }
                    });

                    let (connection, _guard) = attach_test_remote_tunnel(
                        &turn.state,
                        &remote,
                        port,
                        Some(&proxy.session_id),
                        initial_foreign,
                    );
                    ordinary_launch_gate(&turn, &worktree, false);

                    let state_bg = turn.state.clone();
                    let target = RemoteSessionTarget {
                        remote: remote.clone(),
                        remote_session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                        local_session_id: proxy.session_id.clone(),
                    };
                    let tail_thread = std::thread::spawn(move || {
                        state_bg.fetch_remote_session_tail_target(
                            &target,
                            10,
                            None,
                            None,
                            REMOTE_REQUEST_TIMEOUT,
                            None,
                            None,
                            None,
                        )
                    });

                    req_seen_rx
                        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
                        .expect("tail request should reach mock server");
                    // Replace child A with child B while the tail request is in
                    // flight on the SAME still-current RemoteConnection.
                    connection.disconnect();
                    connection.set_test_process(Some(test_remote_process_handle(true)));
                    release_tx.send(()).unwrap();

                    let tail_res = tail_thread.join().unwrap();
                    crate::tests::join_test_server(server);
                    assert!(
                        tail_res.is_err(),
                        "{tag}: in-flight tail from replaced child must be rejected"
                    );
                    assert_eq!(
                        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
                        None,
                        "{tag}: rejected tail from replaced child must not mark open check"
                    );
                    let status = {
                        let inner = turn.state.inner.lock().unwrap();
                        let index = inner.find_session_index(&proxy.session_id).unwrap();
                        inner.sessions[index].session.status
                    };
                    assert_eq!(
                        status,
                        SessionStatus::Idle,
                        "{tag}: rejected tail must not mutate proxy status"
                    );
                }
            }
        }
    }
}

#[test]
fn remote_kill_response_applies_last_scope_mark_before_proxy_removal() {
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

    for (scope_label, scope_case) in [
        ("same", ScopeCase::SameWorktree),
        ("sib", ScopeCase::SiblingWorktree),
        ("fgn", ScopeCase::ProvenForeignHost),
    ] {
        for (check_label, check_kind) in [
            ("c", OpenCheckKind::Carried),
            ("a", OpenCheckKind::ActiveTurn),
        ] {
            let tag = format!("kill-{scope_label}-{check_label}");
            let (turn, worktree) = ordinary_carried_turn(&format!("r9-m3-{tag}"));
            let sibling = matches!(scope_case, ScopeCase::SiblingWorktree)
                .then(|| sibling_worktree(&turn, &format!("r9-m3s-{tag}")));
            let foreign_peer = matches!(scope_case, ScopeCase::ProvenForeignHost);
            let proxy_workdir = match scope_case {
                ScopeCase::SameWorktree => reported_directory(&worktree),
                ScopeCase::SiblingWorktree => reported_directory(sibling.as_ref().unwrap()),
                ScopeCase::ProvenForeignHost => FOREIGN_WORKDIR.to_owned(),
            };
            let proxy = active_proxy(&turn, &proxy_workdir, foreign_peer);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);

            // Kill response omits the killed session (simulating kill-first
            // arrival while the bridge lags after an unseen write).
            let response_body = serde_json::to_string(&StateResponse {
                revision: 14,
                sessions: Vec::new(),
                orchestrators: Vec::new(),
                projects: Vec::new(),
                ..turn.state.snapshot()
            })
            .unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                loop {
                    let mut stream = accept_test_connection(&listener, "remote kill test listener");
                    let req = read_test_http_request(&mut stream);
                    if req.request_line.starts_with("GET /api/health ") {
                        write_test_http_response_peer_may_abandon(
                            &mut stream,
                            StatusCode::OK,
                            "application/json",
                            r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                        );
                        continue;
                    }
                    assert!(
                        req.request_line.starts_with("POST /api/sessions/")
                            && req.request_line.contains("/kill "),
                        "unexpected request line: {}",
                        req.request_line
                    );
                    write_test_http_response(
                        &mut stream,
                        StatusCode::OK,
                        "application/json",
                        &response_body,
                    );
                    break;
                }
            });

            let (_connection, _guard) = attach_test_remote_tunnel(
                &turn.state,
                &remote,
                port,
                Some(&proxy.session_id),
                foreign_peer,
            );
            match check_kind {
                OpenCheckKind::Carried => {
                    ordinary_launch_gate(&turn, &worktree, false);
                }
                OpenCheckKind::ActiveTurn => {
                    start_check_in(&turn, &worktree);
                }
            }

            turn.state
                .proxy_remote_kill_session(&proxy.session_id)
                .unwrap();
            crate::tests::join_test_server(server);

            assert!(
                turn.state
                    .inner
                    .lock()
                    .unwrap()
                    .find_session_index(&proxy.session_id)
                    .is_none(),
                "{tag}: killed proxy should be removed locally"
            );
            let expect_mark = matches!(scope_case, ScopeCase::SameWorktree);
            match check_kind {
                OpenCheckKind::Carried => assert_eq!(
                    turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                    expect_mark,
                    "{tag}: kill removal must apply C2 last-scope mark for same-machine proxy only"
                ),
                OpenCheckKind::ActiveTurn => assert_eq!(
                    check_overlap(&turn).0,
                    expect_mark,
                    "{tag}: kill removal must apply C2 last-scope overlap for same-machine proxy only"
                ),
            }
        }
    }
}

#[test]
fn orchestrator_delta_idle_same_count_body_seq_advance_marks_open_check() {
    #[derive(Clone, Copy)]
    enum ScopeCase {
        SameWorktree,
        SiblingWorktree,
        ProvenForeignHost,
        WorkdirMovedFromChecked,
    }

    for (scope_label, scope_case) in [
        ("same", ScopeCase::SameWorktree),
        ("sib", ScopeCase::SiblingWorktree),
        ("fgn", ScopeCase::ProvenForeignHost),
        ("moved", ScopeCase::WorkdirMovedFromChecked),
    ] {
        for seq_advances in [true, false] {
            let tag = format!("orch-seq-{scope_label}-{seq_advances}");
            let (turn, worktree) = ordinary_carried_turn(&format!("r10-m1-{tag}"));
            let sibling = matches!(
                scope_case,
                ScopeCase::SiblingWorktree | ScopeCase::WorkdirMovedFromChecked
            )
            .then(|| sibling_worktree(&turn, &format!("r10-m1s-{tag}")));
            let foreign_peer = matches!(scope_case, ScopeCase::ProvenForeignHost);
            let initial_workdir = match scope_case {
                ScopeCase::SameWorktree | ScopeCase::WorkdirMovedFromChecked => {
                    reported_directory(&worktree)
                }
                ScopeCase::SiblingWorktree => reported_directory(sibling.as_ref().unwrap()),
                ScopeCase::ProvenForeignHost => FOREIGN_WORKDIR.to_owned(),
            };
            let next_workdir = match scope_case {
                ScopeCase::WorkdirMovedFromChecked => reported_directory(sibling.as_ref().unwrap()),
                _ => initial_workdir.clone(),
            };
            let proxy = active_proxy(&turn, &initial_workdir, foreign_peer);
            let remote = proxy.connection.config();
            let writer_process = proxy.connection.writer_process().expect("live child");
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            let _local_project_id = create_test_remote_project(
                &turn.state,
                &remote,
                &initial_workdir,
                "Remote Orch Project",
                "remote-orch-seq-proj",
            );
            {
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                let record = &mut inner.sessions[index];
                record.session.message_count = 1;
                record.message_start_index = 1;
                record.apply_remote_body_sequence(Some(4), Some("epoch-orch-seq".to_owned()));
            }

            let mut orch_state = sample_remote_orchestrator_state(
                "remote-orch-seq-proj",
                &next_workdir,
                3,
                OrchestratorInstanceStatus::Running,
            )
            .into_state_response();
            let mut idle_summary = {
                let inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&proxy.session_id).unwrap();
                AppState::wire_session_summary_from_record(
                    &turn.state.server_instance_id,
                    &inner.sessions[index],
                )
            };
            idle_summary.id = PROXY_UPSTREAM_SESSION.to_owned();
            idle_summary.remote_id = None;
            idle_summary.status = SessionStatus::Idle;
            idle_summary.workdir = next_workdir;
            idle_summary.message_count = 1;
            idle_summary.body_seq = Some(if seq_advances { 5 } else { 4 });
            idle_summary.body_seq_epoch = Some("epoch-orch-seq".to_owned());
            orch_state.sessions.push(idle_summary);

            ordinary_launch_gate(&turn, &worktree, false);
            turn.state
                .apply_remote_delta_event_for_bridge(
                    &remote,
                    &proxy.connection,
                    Some(&writer_process),
                    DeltaEvent::OrchestratorsUpdated {
                        revision: 3,
                        orchestrators: orch_state.orchestrators,
                        sessions: orch_state.sessions,
                    },
                )
                .unwrap();

            let expect_mark = seq_advances
                && matches!(
                    scope_case,
                    ScopeCase::SameWorktree | ScopeCase::WorkdirMovedFromChecked
                );
            assert_eq!(
                turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                expect_mark,
                "{tag}: idle same-count OrchestratorsUpdated summary with body_seq advance"
            );
        }
    }
}

#[test]
fn stale_orchestrator_launch_binds_active_foreign_child_writer_process() {
    let (turn, worktree) = ordinary_carried_turn("r10-m2-stale-orch");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    let remote = proxy.connection.config();
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);
    let local_project_id = create_test_remote_project(
        &turn.state,
        &remote,
        FOREIGN_WORKDIR,
        "Remote Stale Launch",
        "remote-project-stale-launch",
    );
    let template = turn
        .state
        .create_orchestrator_template(OrchestratorTemplateDraft {
            project_id: Some(local_project_id.clone()),
            ..sample_orchestrator_template_draft()
        })
        .expect("template should be created")
        .template;
    let project = {
        let inner = turn.state.inner.lock().unwrap();
        inner.find_project(&local_project_id).cloned().unwrap()
    };

    let mut launch_state = sample_remote_orchestrator_state(
        "remote-project-stale-launch",
        FOREIGN_WORKDIR,
        2,
        OrchestratorInstanceStatus::Running,
    )
    .into_state_response();
    launch_state.orchestrators[0].id = "remote-orch-stale".to_owned();
    launch_state.orchestrators[0].template_id = template.id.clone();
    launch_state.orchestrators[0].template_snapshot = template.clone();
    for session in &mut launch_state.sessions {
        session.status = SessionStatus::Active;
    }
    let child_remote_id = launch_state.sessions[0].id.clone();
    let launch_response = CreateOrchestratorInstanceResponse {
        orchestrator: launch_state.orchestrators[0].clone(),
        state: launch_state,
    };
    let response_body = serde_json::to_string(&launch_response).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&listener, "stale orch launch listener");
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                );
                continue;
            }
            assert!(
                req.request_line.starts_with("POST /api/orchestrators "),
                "unexpected request line: {}",
                req.request_line
            );
            write_test_http_response(
                &mut stream,
                StatusCode::OK,
                "application/json",
                &response_body,
            );
            break;
        }
    });

    let (connection, _guard) =
        attach_test_remote_tunnel(&turn.state, &remote, port, Some(&proxy.session_id), true);
    let expected_proc = connection.writer_process().expect("live foreign child");

    // Advance the remote snapshot watermark past revision 2 so the launch
    // response takes the stale-launch fallback (`applied_remote_revision == false`).
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.note_remote_applied_revision(&remote.id, 10);
        inner
            .remote_snapshot_applied_revisions
            .insert(remote.id.clone(), 10);
    }

    turn.state
        .create_remote_orchestrator_proxy(&template, &project)
        .expect("stale orchestrator launch should still localize");
    crate::tests::join_test_server(server);

    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner
            .find_remote_session_index(&remote.id, &child_remote_id)
            .expect("stale launch fallback must materialize missing child proxy");
        let recorded = inner.sessions[index]
            .engram
            .remote_writer_process
            .as_ref()
            .expect("stale launch child proxy must record validated writer_process");
        assert!(Arc::ptr_eq(recorded, &expected_proc));
    }

    start_check_in(&turn, &worktree);
    assert_eq!(
        check_overlap(&turn),
        (false, None),
        "Active child materialized by stale proven-foreign launch must keep central credit"
    );
}

#[test]
fn exited_child_is_rejected_and_post_admission_replacement_keeps_admitted_proof() {
    // Part A: An exited-but-still-installed proven-foreign SSH child must be
    // rejected at admission (never slipping past the guard to mark every
    // central worktree when `proves_writer_elsewhere` sees the dead child).
    {
        let (turn, worktree) = ordinary_carried_turn("r10-m3-exited");
        let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
        let remote = proxy.connection.config();
        set_status(&turn, &proxy.session_id, SessionStatus::Idle);
        let child_token = proxy.connection.writer_process().expect("live child");
        let old_lease = turn.state.remote_registry.connection(&remote).unwrap();
        ordinary_launch_gate(&turn, &worktree, false);

        // Kill child process directly WITHOUT clearing `current_writer_process`.
        {
            let process = proxy.connection.test_lock_process();
            process.as_ref().unwrap().kill_and_wait();
        }

        let cmd = DeltaEvent::CommandUpdate {
            revision: 3,
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            message_id: "cmd-dead-child".to_owned(),
            message_index: 0,
            message_count: 1,
            command: "touch dead".to_owned(),
            command_language: Some("shell".to_owned()),
            output: "ok".to_owned(),
            output_language: Some("text".to_owned()),
            status: CommandStatus::Success,
            preview: "touch dead".to_owned(),
            session_mutation_stamp: None,
            session_seq: None,
            body_seq_epoch: None,
        };
        let delta_err = turn
            .state
            .apply_remote_delta_event_for_bridge(
                &remote,
                &proxy.connection,
                Some(&child_token),
                cmd,
            )
            .expect_err("delta from exited-but-installed child must be rejected at admission");
        assert!(
            delta_err
                .downcast_ref::<crate::remote::RemoteAuthorityApplyError>()
                .is_some(),
            "expected RemoteAuthorityApplyError for dead child delta, got {delta_err:#}"
        );

        let mut summary = {
            let inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy.session_id).unwrap();
            AppState::wire_session_summary_from_record(
                &turn.state.server_instance_id,
                &inner.sessions[index],
            )
        };
        summary.id = PROXY_UPSTREAM_SESSION.to_owned();
        summary.remote_id = None;
        summary.status = SessionStatus::Active;
        summary.message_count = 2;
        let snapshot = StateResponse {
            revision: 4,
            sessions: vec![summary],
            orchestrators: Vec::new(),
            projects: Vec::new(),
            ..turn.state.snapshot()
        };
        let bridge_err = turn
            .state
            .apply_remote_state_snapshot_for_bridge(
                &remote,
                &proxy.connection,
                Some(&child_token),
                snapshot.clone(),
                RemoteSnapshotApplyMode::GateBySnapshotRevision,
            )
            .expect_err("bridge snapshot from exited-but-installed child must be rejected");
        assert_eq!(bridge_err.status, StatusCode::CONFLICT);
        let req_err = turn
            .state
            .apply_remote_state_snapshot_for_request(
                &old_lease,
                snapshot,
                RemoteSnapshotApplyMode::GateBySnapshotRevision,
            )
            .expect_err("request snapshot from exited-but-installed child must be rejected");
        assert_eq!(req_err.status, StatusCode::CONFLICT);
        assert_eq!(
            turn.record(|record| record.engram.carried_checks[0].fence.clone()),
            None,
            "rejected frames from exited-but-installed child must not mark open check"
        );
    }

    // Part B: If the installed child is replaced right AFTER
    // `admit_current_writer_process` succeeds and BEFORE marking runs, the
    // atomic admission proof must hold throughout marking for both proven-foreign
    // (keeps credit even if replaced by unproven) and unproven (fences check
    // even if replaced by proven-foreign), without waiting on `Child::wait()`
    // under `StateInner`.
    for initial_foreign in [true, false] {
        for is_snapshot in [false, true] {
            let tag = format!("fgn-{initial_foreign}-snap-{is_snapshot}");
            let (turn, worktree) = ordinary_carried_turn(&format!("r11-m3-{tag}"));
            let proxy = active_proxy(&turn, FOREIGN_WORKDIR, initial_foreign);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            let child_token = proxy.connection.writer_process().expect("live child");
            ordinary_launch_gate(&turn, &worktree, false);

            let hook_ran = Arc::new(AtomicBool::new(false));
            let hook_ran_bg = hook_ran.clone();
            let conn_for_hook = proxy.connection.clone();
            turn.state
                .remote_registry
                .set_test_after_remote_writer_admission(move || {
                    hook_ran_bg.store(true, Ordering::SeqCst);
                    conn_for_hook.disconnect();
                    conn_for_hook
                        .set_test_process(Some(test_remote_process_handle(!initial_foreign)));
                });

            if is_snapshot {
                let mut summary = {
                    let inner = turn.state.inner.lock().unwrap();
                    let index = inner.find_session_index(&proxy.session_id).unwrap();
                    AppState::wire_session_summary_from_record(
                        &turn.state.server_instance_id,
                        &inner.sessions[index],
                    )
                };
                summary.id = PROXY_UPSTREAM_SESSION.to_owned();
                summary.remote_id = None;
                summary.status = SessionStatus::Active;
                summary.message_count = 2;
                turn.state
                    .apply_remote_state_snapshot_for_bridge(
                        &remote,
                        &proxy.connection,
                        Some(&child_token),
                        StateResponse {
                            revision: 5,
                            sessions: vec![summary],
                            orchestrators: Vec::new(),
                            projects: Vec::new(),
                            ..turn.state.snapshot()
                        },
                        RemoteSnapshotApplyMode::GateBySnapshotRevision,
                    )
                    .unwrap();
            } else {
                let cmd = DeltaEvent::CommandUpdate {
                    revision: 5,
                    session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                    message_id: "cmd-admitted-foreign".to_owned(),
                    message_index: 0,
                    message_count: 1,
                    command: "touch admitted".to_owned(),
                    command_language: Some("shell".to_owned()),
                    output: "ok".to_owned(),
                    output_language: Some("text".to_owned()),
                    status: CommandStatus::Success,
                    preview: "touch admitted".to_owned(),
                    session_mutation_stamp: None,
                    session_seq: None,
                    body_seq_epoch: None,
                };
                // Receipt admission succeeded and ran the replacement hook
                // before marking; the later apply-phase lock then rejects the
                // replaced child with RemoteAuthorityApplyError.
                let err = turn
                    .state
                    .apply_remote_delta_event_for_bridge(
                        &remote,
                        &proxy.connection,
                        Some(&child_token),
                        cmd,
                    )
                    .expect_err("apply phase after post-admission replacement must reject");
                assert!(
                    err.downcast_ref::<crate::remote::RemoteAuthorityApplyError>()
                        .is_some(),
                    "{tag}: expected RemoteAuthorityApplyError, got {err:#}"
                );
            }

            assert!(
                hook_ran.load(Ordering::SeqCst),
                "{tag}: post-admission replacement hook must have executed"
            );
            let installed_after = proxy
                .connection
                .writer_process()
                .expect("replacement child installed");
            assert!(
                !Arc::ptr_eq(&installed_after, &child_token),
                "{tag}: hook must have replaced the installed child"
            );
            assert_eq!(
                turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
                !initial_foreign,
                "{tag}: atomic admitted proof must govern marking across post-admission replacement"
            );
        }
    }
}

#[test]
fn busy_live_child_mutex_preserves_admission_and_foreign_proof() {
    for foreign_peer in [true, false] {
        let tag = format!("busy-child-fgn-{foreign_peer}");
        let (turn, worktree) = ordinary_carried_turn(&format!("r11-busy-{tag}"));
        let proxy = active_proxy(&turn, FOREIGN_WORKDIR, foreign_peer);
        let remote = proxy.connection.config();
        set_status(&turn, &proxy.session_id, SessionStatus::Idle);
        let child_token = proxy.connection.writer_process().expect("live child");
        let child_mutex = {
            let process = proxy.connection.test_lock_process();
            process.as_ref().unwrap().child.clone()
        };

        // Hold the live child's mutex on another thread (simulating a
        // concurrent non-teardown probe) across both delta admission and
        // check-boundary foreign-peer proof.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _child_guard = child_mutex.lock().expect("child mutex poisoned");
            locked_tx.send(()).unwrap();
            release_rx.recv_timeout(TEST_PHASE_DEADLOCK_GUARD).unwrap();
        });
        locked_rx
            .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
            .expect("holder should acquire child mutex");

        // 1. Delta admission must NOT reject a busy live child; unproven marks
        // on receipt and proven-foreign keeps credit.
        ordinary_launch_gate(&turn, &worktree, false);
        let cmd = DeltaEvent::CommandUpdate {
            revision: 3,
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            message_id: "cmd-while-child-busy".to_owned(),
            message_index: 0,
            message_count: 1,
            command: "touch busy".to_owned(),
            command_language: Some("shell".to_owned()),
            output: "ok".to_owned(),
            output_language: Some("text".to_owned()),
            status: CommandStatus::Success,
            preview: "touch busy".to_owned(),
            session_mutation_stamp: None,
            session_seq: None,
            body_seq_epoch: None,
        };
        turn.state
            .apply_remote_delta_event_for_bridge(
                &remote,
                &proxy.connection,
                Some(&child_token),
                cmd,
            )
            .expect("busy live child must not be spuriously rejected at admission");
        assert_eq!(
            turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
            !foreign_peer,
            "{tag}: busy live child delta must preserve receipt mark / foreign proof"
        );

        // 2. Check-boundary `proves_writer_elsewhere` must ALSO preserve foreign
        // proof while the live child mutex is contended.
        assert_eq!(
            proxy
                .connection
                .proves_writer_elsewhere(&remote, &child_token),
            foreign_peer,
            "{tag}: proves_writer_elsewhere must preserve foreign proof while child mutex is busy"
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }
}

#[test]
fn health_success_before_process_publication_waits_and_binds_published_child_for_request_and_bridge()
 {
    let (turn, worktree) = ordinary_carried_turn("r12-startup-pub");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, false);
    let remote = proxy.connection.config();
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);
    let proxy_session_id = proxy.session_id.clone();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock remote listener");
    let port = listener.local_addr().unwrap().port();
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
        .expect("remote connection inserted");
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy_session_id).unwrap();
        note_engram_remote_writer_process(&mut inner.sessions[index], None);
    }

    let state_response_json = serde_json::to_string(&StateResponse {
        revision: 3,
        sessions: Vec::new(),
        orchestrators: Vec::new(),
        projects: Vec::new(),
        ..turn.state.snapshot()
    })
    .unwrap();
    let frame1_json = serde_json::to_string(&DeltaEvent::CommandUpdate {
        revision: 4,
        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
        message_id: "cmd-bridge-startup-1".to_owned(),
        message_index: 0,
        message_count: 1,
        command: "touch startup-live".to_owned(),
        command_language: Some("shell".to_owned()),
        output: "ok".to_owned(),
        output_language: Some("text".to_owned()),
        status: CommandStatus::Success,
        preview: "touch startup-live".to_owned(),
        session_mutation_stamp: None,
        session_seq: None,
        body_seq_epoch: None,
    })
    .unwrap();
    let frame2_json = serde_json::to_string(&DeltaEvent::CommandUpdate {
        revision: 5,
        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
        message_id: "cmd-bridge-startup-2".to_owned(),
        message_index: 1,
        message_count: 2,
        command: "touch startup-replaced".to_owned(),
        command_language: Some("shell".to_owned()),
        output: "ok".to_owned(),
        output_language: Some("text".to_owned()),
        status: CommandStatus::Success,
        preview: "touch startup-replaced".to_owned(),
        session_mutation_stamp: None,
        session_seq: None,
        body_seq_epoch: None,
    })
    .unwrap();

    let (send_frame2_tx, send_frame2_rx) = std::sync::mpsc::channel();
    let (frame2_closed_tx, frame2_closed_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};

        loop {
            let mut stream = accept_test_connection(&listener, "r12 startup mock remote");
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                );
            } else if req.request_line.starts_with("GET /api/state") {
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    &state_response_json,
                );
            } else if req.request_line.starts_with("GET /api/events") {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: delta\ndata: {frame1_json}\n\n"
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.flush().unwrap();
                send_frame2_rx
                    .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
                    .expect("release second SSE frame");
                let tail = format!("event: delta\ndata: {frame2_json}\n\n");
                stream.write_all(tail.as_bytes()).unwrap();
                stream.flush().unwrap();
                // Wait for the client bridge to reject frame 2 and close the
                // replaced stream before signaling completion. A timeout on the
                // shared deadlock guard must fail the test rather than report
                // closure.
                stream
                    .set_read_timeout(Some(TEST_PHASE_DEADLOCK_GUARD))
                    .unwrap();
                let mut eof = [0u8; 1];
                match stream.read(&mut eof) {
                    Ok(0) => {}
                    Ok(n) => panic!("unexpected {n} trailing byte(s) on replaced SSE stream"),
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::BrokenPipe
                        ) => {}
                    Err(err) => panic!(
                        "replaced SSE stream did not close cleanly before deadlock guard: {err}"
                    ),
                }
                frame2_closed_tx.send(()).unwrap();
                break;
            } else {
                panic!("unexpected mock remote request: {}", req.request_line);
            }
        }
    });

    // Confirm `/api/health` is ALREADY succeeding while `current_writer_process`
    // is still unpublished (`None`), matching the exact startup window between
    // `wait_for_remote_health` and `store_process_locked`.
    assert!(connection.writer_process().is_none());
    let preflight_health = reqwest::blocking::Client::new()
        .get(format!("http://127.0.0.1:{port}/api/health"))
        .send()
        .expect("preflight health request");
    assert!(preflight_health.status().is_success());

    // 1. Request sender must NOT take the health fast path before publication;
    // it must wait on `connection.process` and bind the published child token.
    let (req_reached_tx, req_reached_rx) = std::sync::mpsc::channel();
    turn.state
        .remote_registry
        .set_test_before_remote_process_lock(move || {
            req_reached_tx.send(()).unwrap();
        });
    let mut startup_guard = connection.test_lock_process();
    let req_state = turn.state.clone();
    let req_remote = remote.clone();
    let (req_done_tx, req_done_rx) = std::sync::mpsc::channel();
    let req_thread = std::thread::spawn(move || {
        let res = req_state.remote_registry.request_state_with_lease(
            &req_remote,
            reqwest::Method::GET,
            "/api/state",
            &[],
            None,
        );
        req_done_tx.send(res).unwrap();
    });
    req_reached_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("request must skip unpublished health fast path and wait for process lock");

    let req_handle = test_remote_process_handle(true);
    let req_published_token = req_handle.writer_process.clone();
    connection.publish_test_process_locked(&mut startup_guard, Some(req_handle));
    drop(startup_guard);

    let (_remote_state, lease) = req_done_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("request result")
        .expect("request should succeed after publication");
    req_thread.join().unwrap();
    let observed_req_token = lease
        .writer_process
        .as_ref()
        .expect("request lease must bind the published SSH child");
    assert!(
        Arc::ptr_eq(observed_req_token, &req_published_token),
        "request lease must carry the exact published child identity"
    );
    {
        let mut inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            turn.state
                .admit_remote_request_writer_proof_locked(&mut inner, &lease)
                .expect("published foreign child should admit"),
            Some(true)
        );
    }
    connection.set_test_process(Some(test_remote_process_handle(false)));
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let err = turn
            .state
            .admit_remote_request_writer_proof_locked(&mut inner, &lease)
            .expect_err("request bound to replaced child must fail admission");
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
    }

    // 2. SSE event bridge must ALSO wait for child publication when health is
    // already succeeding, bind the published proven-foreign child (preserving
    // credit on frame 1), and reject buffered frame 2 after same-route child
    // replacement without marking the open check.
    connection.set_test_process(None);
    ordinary_launch_gate(&turn, &worktree, false);
    let mut delta_rx = turn.state.subscribe_delta_events();

    let (bridge_reached_tx, bridge_reached_rx) = std::sync::mpsc::channel();
    turn.state
        .remote_registry
        .set_test_before_remote_process_lock(move || {
            bridge_reached_tx.send(()).unwrap();
        });
    let (frame1_admitted_tx, frame1_admitted_rx) = std::sync::mpsc::channel();
    turn.state
        .remote_registry
        .set_test_after_remote_writer_admission(move || {
            frame1_admitted_tx.send(()).unwrap();
        });

    let mut bridge_startup_guard = connection.test_lock_process();
    turn.state
        .remote_registry
        .start_event_bridge_by_id(turn.state.clone(), &remote.id);
    bridge_reached_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("SSE bridge must skip unpublished health fast path and wait for process lock");

    let bridge_handle = test_remote_process_handle(true);
    connection.publish_test_process_locked(&mut bridge_startup_guard, Some(bridge_handle));
    drop(bridge_startup_guard);

    frame1_admitted_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("SSE frame 1 must pass writer admission on published child");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(TEST_PHASE_DEADLOCK_GUARD, async {
            loop {
                match delta_rx.recv().await {
                    Ok(payload) if payload.contains("cmd-bridge-startup-1") => break,
                    Ok(_) => continue,
                    Err(err) => panic!("delta broadcast closed before frame 1 applied: {err}"),
                }
            }
        })
        .await
        .expect("SSE frame 1 must finish applying");
    });

    {
        let inner = turn.state.inner.lock().unwrap();
        let proxy_record = inner
            .sessions
            .iter()
            .find(|record| record.session.id == proxy_session_id)
            .expect("proxy record present");
        assert_eq!(proxy_record.session.messages.len(), 1);
    }
    assert!(
        turn.record(|record| record.engram.carried_checks[0].fence.is_none()),
        "live proven-foreign SSE stream opened during startup must preserve check credit"
    );

    // Replace the SSH child on the same route with an UNPROVEN child and send
    // buffered frame 2 on the original stream. Because the stream carries the
    // published child identity (not None), frame 2 must fail admission and must
    // NOT mark the open check.
    let child_a_token = connection
        .writer_process()
        .expect("published child A token before replacement");
    connection
        .event_bridge_shutdown
        .store(true, Ordering::SeqCst);
    connection.set_test_process(Some(test_remote_process_handle(false)));
    let child_b_token = connection
        .writer_process()
        .expect("replacement child B token");
    let (frame2_checked_tx, frame2_checked_rx) = std::sync::mpsc::channel();
    turn.state
        .remote_registry
        .set_test_before_remote_delta_authority_check(move || {
            frame2_checked_tx.send(()).unwrap();
        });
    send_frame2_tx.send(()).unwrap();
    frame2_checked_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("SSE frame 2 must reach delta authority check");
    frame2_closed_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("bridge must reject frame 2 and close replaced stream");

    {
        let inner = turn.state.inner.lock().unwrap();
        let proxy_record = inner
            .sessions
            .iter()
            .find(|record| record.session.id == proxy_session_id)
            .expect("proxy record present");
        assert_eq!(
            proxy_record.session.messages.len(),
            1,
            "buffered frame 2 on replaced stream must not apply"
        );
    }
    assert!(
        turn.record(|record| record.engram.carried_checks[0].fence.is_none()),
        "buffered frame 2 on replaced stream must not mark open check after child replacement"
    );

    // Buffered control frames (`outputLimit` and `lagged`) from replaced child
    // A must NOT latch `REMOTE_STREAM_OUTPUT_LIMIT` or invalidate replacement
    // child B's state continuity.
    let continuity_before = connection
        .state_continuity_generation
        .load(Ordering::SeqCst);
    let mut stale_recovery = RemoteEventStreamRecovery::with_writer_process(Some(child_a_token));
    let mut stale_event = String::new();
    let mut stale_data = Vec::new();
    let output_limit_err = process_remote_event_stream_reader_with_authority(
        &turn.state,
        &remote.id,
        Some((&remote, &connection)),
        std::io::BufReader::new(&b"event: outputLimit\ndata: {}\n\n"[..]),
        &mut stale_event,
        &mut stale_data,
        &mut stale_recovery,
    )
    .expect_err("buffered outputLimit from replaced child A must fail admission");
    assert!(
        !output_limit_err.is::<RemoteOutputLimitTerminal>(),
        "stale child A outputLimit must not be classified as terminal outputLimit"
    );
    assert!(
        !connection.output_limited(),
        "stale child A outputLimit must not disable replacement child B"
    );
    assert_eq!(
        connection
            .state_continuity_generation
            .load(Ordering::SeqCst),
        continuity_before,
        "stale child A outputLimit must not bump replacement child B's continuity generation"
    );
    let mut stale_lagged_event = String::new();
    let mut stale_lagged_data = Vec::new();
    assert!(
        process_remote_event_stream_reader_with_authority(
            &turn.state,
            &remote.id,
            Some((&remote, &connection)),
            std::io::BufReader::new(&b"event: lagged\n\n"[..]),
            &mut stale_lagged_event,
            &mut stale_lagged_data,
            &mut stale_recovery,
        )
        .is_err(),
        "buffered lagged frame from replaced child A must fail admission"
    );

    // By contrast, an `outputLimit` from the live replacement child B DOES
    // latch `REMOTE_STREAM_OUTPUT_LIMIT` and surface `RemoteOutputLimitTerminal`.
    let mut live_recovery = RemoteEventStreamRecovery::with_writer_process(Some(child_b_token));
    let mut live_event = String::new();
    let mut live_data = Vec::new();
    let live_output_limit_err = process_remote_event_stream_reader_with_authority(
        &turn.state,
        &remote.id,
        Some((&remote, &connection)),
        std::io::BufReader::new(&b"event: outputLimit\ndata: {}\n\n"[..]),
        &mut live_event,
        &mut live_data,
        &mut live_recovery,
    )
    .expect_err("live child B outputLimit must return terminal error");
    assert!(
        live_output_limit_err.is::<RemoteOutputLimitTerminal>(),
        "live child B outputLimit must return RemoteOutputLimitTerminal"
    );
    assert!(
        connection.output_limited(),
        "live child B outputLimit must latch REMOTE_STREAM_OUTPUT_LIMIT"
    );
    assert_ne!(
        connection
            .state_continuity_generation
            .load(Ordering::SeqCst),
        continuity_before,
        "live child B outputLimit must advance state continuity generation"
    );

    connection.stop_event_bridge();
    server.join().unwrap();
}

#[test]
fn idle_to_active_foreign_proxy_between_check_discovery_and_end_preserves_credit_while_inconclusive_stays_conservative()
 {
    // 1. Proven-foreign proxy starts Idle when a check-end snapshots
    // `engram_unresolved_writers` (so it is omitted from the off-lock probe
    // list), then becomes Active via an admitted summary before the final
    // locked `engram_other_writer_cause_cached` count. Its still-current
    // foreign child proof must prevent withholding check credit.
    for foreign_peer in [true, false] {
        let tag = format!("idle-to-active-fgn-{foreign_peer}");
        let (turn, worktree) = ordinary_carried_turn(&format!("r13-{tag}"));
        let proxy = active_proxy(&turn, FOREIGN_WORKDIR, foreign_peer);
        let remote = proxy.connection.config();
        let child_token = proxy.connection.writer_process().expect("live child");
        set_status(&turn, &proxy.session_id, SessionStatus::Idle);
        let root = engram_path_key(&worktree);
        let check_session_index = turn
            .state
            .inner
            .lock()
            .unwrap()
            .find_session_index(&turn.session_id)
            .unwrap();

        // Start an ordinary active check so check completion will count writers.
        start_check_in(&turn, &worktree);

        // Snapshot unresolved writers at the check-end boundary while the proxy
        // is still Idle: the Idle proxy is omitted from the probe list.
        let unresolved = {
            let mut inner = turn.state.inner.lock().unwrap();
            engram_unresolved_writers(&mut inner, check_session_index)
        };
        assert!(
            unresolved.is_empty(),
            "{tag}: Idle proxy must be omitted from pre-probe unresolved_writers"
        );

        // While the check-end boundary is off-lock, the live child delivers an
        // admitted Active summary for the outside workdir.
        let active_summary = {
            let inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy.session_id).unwrap();
            let mut summary = crate::tests::test_state_session_summary_from_session(
                &inner.sessions[index].session,
            );
            summary.id = PROXY_UPSTREAM_SESSION.to_owned();
            summary.remote_id = None;
            summary.workdir = FOREIGN_WORKDIR.to_owned();
            summary.status = SessionStatus::Active;
            summary
        };
        turn.state
            .apply_remote_delta_event_for_bridge(
                &remote,
                &proxy.connection,
                Some(&child_token),
                DeltaEvent::SessionCreated {
                    revision: 4,
                    session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                    session: active_summary,
                },
            )
            .expect("admitted Active summary should apply");

        // Final locked count at check completion must honor the live foreign
        // child proof when foreign_peer=true, and remain conservative when
        // foreign_peer=false.
        let resolved = engram_resolve_writer_worktrees(unresolved, &turn.state.remote_registry);
        let cause = {
            let mut inner = turn.state.inner.lock().unwrap();
            engram_note_writer_worktrees(&mut inner, resolved);
            engram_other_writer_cause_cached(&mut inner, check_session_index, &root)
        };
        assert_eq!(
            cause.is_some(),
            !foreign_peer,
            "{tag}: check-end writer count returned unexpected cause: {cause:?}"
        );
    }

    // 2. Real summary-refresh paths (`DeltaEvent::SessionCreated` and broad
    // snapshot `apply_remote_state_if_newer_locked`) must retain a cached
    // same-child `InconclusiveProxy` OR local `Worktree(root)` resolution when
    // no fresh off-lock path probe ran (because no check was open during
    // preparation), and MUST still both mark an open check and withhold credit
    // at check end even when the live SSH child is proven foreign.
    for (label, cached_resolution, expected_fragment) in [
        (
            "inconclusive",
            EngramWriterWorkdir::InconclusiveProxy,
            "inconclusive",
        ),
        (
            "local-worktree",
            EngramWriterWorkdir::Worktree(String::new()),
            "works in this worktree",
        ),
    ] {
        // 2a. Real `DeltaEvent::SessionCreated` path: no check open at
        // preparation (empty off-lock paths), then check opens right before the
        // locked authority/apply critical section via
        // `set_test_before_remote_delta_authority_check`.
        let (turn, worktree) = ordinary_carried_turn(&format!("r14-delta-retain-{label}"));
        let root = engram_path_key(&worktree);
        let resolution = match &cached_resolution {
            EngramWriterWorkdir::Worktree(_) => EngramWriterWorkdir::Worktree(root.clone()),
            other => other.clone(),
        };
        let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
        let remote = proxy.connection.config();
        let child_token = proxy
            .connection
            .writer_process()
            .expect("live foreign child");
        let check_session_index = turn
            .state
            .inner
            .lock()
            .unwrap()
            .find_session_index(&turn.session_id)
            .unwrap();
        let active_summary = {
            let mut inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy.session_id).unwrap();
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.sessions[index].engram.workdir_worktree =
                Some((FOREIGN_WORKDIR.to_owned(), resolution.clone()));
            let mut summary = crate::tests::test_state_session_summary_from_session(
                &inner.sessions[index].session,
            );
            summary.id = PROXY_UPSTREAM_SESSION.to_owned();
            summary.remote_id = None;
            summary.workdir = FOREIGN_WORKDIR.to_owned();
            summary.status = SessionStatus::Active;
            summary
        };
        // No check is open yet when `prepare_engram_remote_writer_workdirs`
        // runs off-lock, so `paths` is empty. Open an active check right before
        // the locked authority section to exercise the exact unprobed-summary
        // interleave.
        let mut hook_recorder = turn.recorder();
        let hook_cwd = reported_directory(&worktree);
        turn.state
            .remote_registry
            .set_test_before_remote_delta_authority_check(move || {
                hook_recorder
                    .command_started_in("check", SIZE_TEST, Some(SIZE_TEST), Some(&hook_cwd))
                    .expect("the check should record");
            });
        turn.state
            .apply_remote_delta_event_for_bridge(
                &remote,
                &proxy.connection,
                Some(&child_token),
                DeltaEvent::SessionCreated {
                    revision: 4,
                    session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                    session: active_summary,
                },
            )
            .expect("admitted Active SessionCreated summary should apply");
        turn.wait_for_snapshots();
        let (overlapped, overlap_cause) = check_overlap(&turn);
        assert!(
            overlapped,
            "r14-delta-{label}: unprobed SessionCreated must still mark open check using cached {label}"
        );
        assert!(
            overlap_cause
                .as_deref()
                .is_some_and(|cause| cause.contains(expected_fragment)),
            "r14-delta-{label}: unexpected presence overlap cause: {overlap_cause:?}"
        );
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let cause_after_delta =
                engram_other_writer_cause_cached(&mut inner, check_session_index, &root)
                    .expect("cached resolution must survive real SessionCreated refresh");
            assert!(
                cause_after_delta.contains(expected_fragment),
                "r14-delta-{label}: unexpected end-time cause: {cause_after_delta}"
            );
        }

        // 2b. Real broad snapshot path (`apply_remote_state_if_newer_locked`
        // with empty off-lock `paths`, i.e., prepared before any check opened).
        let (turn_snap, worktree_snap) = ordinary_carried_turn(&format!("r14-snap-retain-{label}"));
        let root_snap = engram_path_key(&worktree_snap);
        let resolution_snap = match &cached_resolution {
            EngramWriterWorkdir::Worktree(_) => EngramWriterWorkdir::Worktree(root_snap.clone()),
            other => other.clone(),
        };
        let proxy_snap = active_proxy(&turn_snap, FOREIGN_WORKDIR, true);
        let remote_snap = proxy_snap.connection.config();
        let child_snap = proxy_snap
            .connection
            .writer_process()
            .expect("live foreign child");
        let check_idx_snap = turn_snap
            .state
            .inner
            .lock()
            .unwrap()
            .find_session_index(&turn_snap.session_id)
            .unwrap();
        let active_summary_snap = {
            let mut inner = turn_snap.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy_snap.session_id).unwrap();
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.sessions[index].engram.workdir_worktree =
                Some((FOREIGN_WORKDIR.to_owned(), resolution_snap));
            let mut summary = crate::tests::test_state_session_summary_from_session(
                &inner.sessions[index].session,
            );
            summary.id = PROXY_UPSTREAM_SESSION.to_owned();
            summary.remote_id = None;
            summary.workdir = FOREIGN_WORKDIR.to_owned();
            summary.status = SessionStatus::Active;
            summary
        };
        let snap_state = StateResponse {
            revision: 6,
            sessions: vec![active_summary_snap],
            orchestrators: Vec::new(),
            projects: Vec::new(),
            ..turn_snap.state.snapshot()
        };
        // Prepare off-lock while NO check is open -> `paths` is empty.
        let mut empty_snap_workdirs = turn_snap.state.prepare_engram_remote_snapshot_writers(
            &remote_snap.id,
            &snap_state,
            None,
            Some(&child_snap),
        );
        empty_snap_workdirs.set_admitted_foreign_proof(Some(true));
        // Now start a check before applying the prepared snapshot.
        start_check_in(&turn_snap, &worktree_snap);
        assert_eq!(
            check_overlap(&turn_snap),
            (false, None),
            "r14-snap-{label}: check starts unmarked while proxy is Idle"
        );
        {
            let mut inner = turn_snap.state.inner.lock().unwrap();
            let outcome = apply_remote_state_if_newer_locked(
                &mut inner,
                &remote_snap.id,
                &snap_state,
                None,
                RemoteSnapshotApplyMode::GateBySnapshotRevision,
                &empty_snap_workdirs,
            );
            assert!(
                outcome.is_applied(),
                "r14-snap-{label}: snapshot must apply"
            );
            let cause_after_snap =
                engram_other_writer_cause_cached(&mut inner, check_idx_snap, &root_snap)
                    .expect("cached resolution must survive real broad snapshot refresh");
            assert!(
                cause_after_snap.contains(expected_fragment),
                "r14-snap-{label}: unexpected end-time cause: {cause_after_snap}"
            );
        }
        let (overlapped, overlap_cause) = check_overlap(&turn_snap);
        assert!(
            overlapped,
            "r14-snap-{label}: unprobed snapshot must still mark open check using cached {label}"
        );
        assert!(
            overlap_cause
                .as_deref()
                .is_some_and(|cause| cause.contains(expected_fragment)),
            "r14-snap-{label}: unexpected presence overlap cause: {overlap_cause:?}"
        );
    }
}

#[test]
fn same_route_child_replacement_rejects_pre_dispatch_send_and_surfaces_unknown_outcome_for_inflight_mutation()
 {
    let (turn, _worktree) = ordinary_carried_turn("r13-child-replace-dispatch");
    let listener_a = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener A");
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener B");
    let port_b = listener_b.local_addr().unwrap().port();
    assert_ne!(port_a, port_b);

    let remote = RemoteConfig {
        id: "ssh-r13-replace".to_owned(),
        name: "Replace Dispatch Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("203.0.113.21".to_owned()),
        port: Some(22),
        user: Some("greg".to_owned()),
    };
    let project = {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.preferences.remotes.push(remote.clone());
        let mut project = inner.projects[0].clone();
        project.id = "project-r13-replace".to_owned();
        project.name = "Remote Replace Project".to_owned();
        project.root_path = FOREIGN_WORKDIR.to_owned();
        project.remote_id = remote.id.clone();
        project.remote_project_id = Some("remote-project-r13".to_owned());
        inner.projects.push(project.clone());
        project
    };
    crate::tests::insert_test_remote_connection(
        &turn.state,
        &remote,
        port_a,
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
        .expect("remote connection inserted");

    let created_session_json = {
        let inner = turn.state.inner.lock().unwrap();
        let mut created = inner.sessions[0].session.clone();
        created.id = "remote-created-r13".to_owned();
        created.remote_id = None;
        created.project_id = Some("remote-project-r13".to_owned());
        created.workdir = FOREIGN_WORKDIR.to_owned();
        serde_json::to_string(&CreateSessionResponse {
            session_id: created.id.clone(),
            session: created,
            revision: 10,
            server_instance_id: "remote-instance-a".to_owned(),
        })
        .unwrap()
    };

    let a_posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let b_posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let a_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let b_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop_servers = Arc::new(AtomicBool::new(false));

    let spawn_mock = |listener: std::net::TcpListener,
                      posts: Arc<std::sync::atomic::AtomicUsize>,
                      events: Arc<std::sync::atomic::AtomicUsize>,
                      stop: Arc<AtomicBool>,
                      create_body: String,
                      label: &'static str| {
        std::thread::spawn(move || {
            loop {
                let mut stream = accept_test_connection(&listener, label);
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let req = read_test_http_request(&mut stream);
                if req.request_line.starts_with("GET /api/health ") {
                    write_test_http_response_peer_may_abandon(
                        &mut stream,
                        StatusCode::OK,
                        "application/json",
                        r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                    );
                } else if req.request_line.starts_with("POST /api/sessions ") {
                    posts.fetch_add(1, Ordering::SeqCst);
                    write_test_http_response(
                        &mut stream,
                        StatusCode::OK,
                        "application/json",
                        &create_body,
                    );
                } else if req.request_line.starts_with("GET /api/events") {
                    events.fetch_add(1, Ordering::SeqCst);
                    write_test_http_response_peer_may_abandon(
                        &mut stream,
                        StatusCode::OK,
                        "text/event-stream",
                        "",
                    );
                } else {
                    panic!("{label}: unexpected request {}", req.request_line);
                }
            }
        })
    };

    let server_a = spawn_mock(
        listener_a,
        Arc::clone(&a_posts),
        Arc::clone(&a_events),
        Arc::clone(&stop_servers),
        created_session_json.clone(),
        "r13 child A",
    );
    let server_b = spawn_mock(
        listener_b,
        Arc::clone(&b_posts),
        Arc::clone(&b_events),
        Arc::clone(&stop_servers),
        created_session_json,
        "r13 child B",
    );

    let make_create_req = || CreateSessionRequest {
        agent: Some(Agent::Codex),
        name: Some("Remote R13".to_owned()),
        workdir: Some(FOREIGN_WORKDIR.to_owned()),
        project_id: Some(project.id.clone()),
        model: None,
        approval_policy: None,
        reasoning_effort: None,
        sandbox_mode: None,
        cursor_mode: None,
        claude_approval_mode: None,
        claude_effort: None,
        gemini_approval_mode: None,
        gemini_inherited_effort: None,
        gemini_requested_effort: None,
        opencode_approval_mode: None,
        kimi_approval_mode: None,
        kimi_mode: None,
    };

    // 1. Pre-dispatch supersession on `POST /api/sessions`: child A is replaced
    // by child B (on port_b) right after `ensure_available` returns child A.
    // The request must be rejected BEFORE dispatch with 0 POSTs sent to A or B.
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let conn_pre = Arc::clone(&connection);
    turn.state
        .remote_registry
        .set_test_before_remote_request_send(move || {
            conn_pre.set_test_process(Some(test_remote_process_handle_on_port(true, port_b)));
        });
    let err_pre = turn
        .state
        .create_remote_session_proxy(make_create_req(), project.clone())
        .err()
        .expect("pre-dispatch child replacement must reject before sending");
    assert_eq!(err_pre.status, StatusCode::CONFLICT);
    assert_eq!(err_pre.message, REMOTE_CONNECTION_CHANGED_DURING_CREATE);
    assert_eq!(a_posts.load(Ordering::SeqCst), 0);
    assert_eq!(b_posts.load(Ordering::SeqCst), 0);

    // 2. Pre-dispatch supersession on SSE bridge: child A is replaced by child
    // B right after `ensure_available` returns child A. Bridge must NOT open an
    // SSE stream against A or B with A's stale token.
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let conn_sse = Arc::clone(&connection);
    let (sse_replaced_tx, sse_replaced_rx) = std::sync::mpsc::channel();
    let (bridge_exited_tx, bridge_exited_rx) = std::sync::mpsc::channel();
    turn.state
        .remote_registry
        .set_test_on_remote_bridge_exit(move || {
            bridge_exited_tx.send(()).unwrap();
        });
    turn.state
        .remote_registry
        .set_test_before_remote_event_stream_open(move || {
            conn_sse.event_bridge_shutdown.store(true, Ordering::SeqCst);
            conn_sse.set_test_process(Some(test_remote_process_handle_on_port(true, port_b)));
            sse_replaced_tx.send(()).unwrap();
        });
    turn.state
        .remote_registry
        .start_event_bridge_by_id(turn.state.clone(), &remote.id);
    sse_replaced_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("SSE pre-open replacement hook should run");
    bridge_exited_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("SSE bridge must exit after pre-open supersession");
    assert_eq!(a_events.load(Ordering::SeqCst), 0);
    assert_eq!(b_events.load(Ordering::SeqCst), 0);

    // 3. In-flight `POST /api/sessions` actually executes through child A, then
    // child A is replaced by child B before localization (`set_test_after_json_decode`).
    // Localization must surface the uncertain outcome (502 Bad Gateway), NOT a
    // pre-dispatch 409 conflict that invites duplicate creation.
    connection
        .event_bridge_shutdown
        .store(false, Ordering::SeqCst);
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let conn_post = Arc::clone(&connection);
    turn.state
        .remote_registry
        .set_test_after_json_decode(move || {
            conn_post
                .event_bridge_shutdown
                .store(true, Ordering::SeqCst);
            conn_post.set_test_process(Some(test_remote_process_handle_on_port(true, port_b)));
        });
    let err_inflight = turn
        .state
        .create_remote_session_proxy(make_create_req(), project.clone())
        .err()
        .expect("in-flight mutation after child replacement must not admit silently");
    assert_eq!(a_posts.load(Ordering::SeqCst), 1);
    assert_eq!(b_posts.load(Ordering::SeqCst), 0);
    assert_eq!(err_inflight.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        err_inflight.message,
        REMOTE_MUTATION_OUTCOME_UNKNOWN_AFTER_TRANSPORT_CHANGE
    );

    connection.stop_event_bridge();
    stop_servers.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_a));
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_b));
    server_a.join().unwrap();
    server_b.join().unwrap();
}

#[test]
fn marker_creation_and_body_read_failure_surface_unknown_outcome_after_child_replacement() {
    let (turn, _worktree) = ordinary_carried_turn("r14-marker-body-replace");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    let remote = proxy.connection.config();

    let listener_a = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener A");
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener B");
    let port_b = listener_b.local_addr().unwrap().port();

    crate::tests::insert_test_remote_connection(
        &turn.state,
        &remote,
        port_a,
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
        .expect("remote connection inserted");

    let marker_response_json = serde_json::to_string(&ConversationMarkerResponse {
        marker: ConversationMarker {
            id: "marker-r14-1".to_owned(),
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            kind: ConversationMarkerKind::Decision,
            name: "Decision R14".to_owned(),
            body: Some("Committed upstream".to_owned()),
            color: "#3b82f6".to_owned(),
            message_id: "msg-1".to_owned(),
            message_index_hint: 0,
            end_message_id: None,
            end_message_index_hint: None,
            created_at: "2026-12-16T00:00:00Z".to_owned(),
            updated_at: "2026-12-16T00:00:00Z".to_owned(),
            created_by: ConversationMarkerAuthor::User,
        },
        revision: 12,
        server_instance_id: "remote-instance-a".to_owned(),
        session_mutation_stamp: Some(1),
    })
    .unwrap();

    let stop_servers = Arc::new(AtomicBool::new(false));
    let conn_for_trunc = Arc::clone(&connection);
    let stop_a = Arc::clone(&stop_servers);
    let server_a = std::thread::spawn(move || {
        use std::io::Write;

        loop {
            let mut stream = accept_test_connection(&listener_a, "r14 marker child A");
            if stop_a.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                );
            } else if req.request_line.starts_with("POST /api/sessions/")
                && req.request_line.contains("/markers ")
            {
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    &marker_response_json,
                );
            } else if req.request_line.starts_with("POST /api/truncated ")
                || req.request_line.starts_with("GET /api/truncated ")
            {
                // Send valid HTTP 200 headers promising 200 bytes, replace
                // child A with child B mid-body, and close after 5 bytes so
                // `decode_remote_json` hits a post-header body read failure.
                let partial = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{\"ok\"";
                let _ = stream.write_all(partial.as_bytes());
                let _ = stream.flush();
                conn_for_trunc
                    .set_test_process(Some(test_remote_process_handle_on_port(true, port_b)));
                drop(stream);
            } else {
                panic!("r14 child A: unexpected request {}", req.request_line);
            }
        }
    });

    let stop_b = Arc::clone(&stop_servers);
    let server_b = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&listener_b, "r14 marker child B");
            if stop_b.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-instance"}"#,
                );
            } else {
                panic!("r14 child B: unexpected request {}", req.request_line);
            }
        }
    });

    // 1. Remote marker creation (`POST /api/sessions/{id}/markers` ->
    // `apply_remote_delta_event_for_request`) with child replacement after
    // decode must surface the uncertain outcome (502 Bad Gateway), NOT 409.
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let conn_after_decode = Arc::clone(&connection);
    turn.state
        .remote_registry
        .set_test_after_json_decode(move || {
            conn_after_decode
                .set_test_process(Some(test_remote_process_handle_on_port(true, port_b)));
        });
    let err_marker = turn
        .state
        .create_conversation_marker(
            &proxy.session_id,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Decision,
                name: "Decision R14".to_owned(),
                body: Some("Committed upstream".to_owned()),
                color: "#3b82f6".to_owned(),
                message_id: "msg-1".to_owned(),
                end_message_id: None,
            },
        )
        .err()
        .expect("marker creation after post-decode child replacement must fail");
    assert_eq!(err_marker.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        err_marker.message,
        REMOTE_MUTATION_OUTCOME_UNKNOWN_AFTER_TRANSPORT_CHANGE
    );
    assert!(
        matches!(
            err_marker.kind,
            Some(ApiErrorKind::RemoteConnectionUnavailable)
        ),
        "marker 502 via anyhow-wrapped delta path must preserve RemoteConnectionUnavailable kind: {:?}",
        err_marker.kind
    );

    // 2a. Post-header response body read failure on a mutating POST when the
    // SSH child was replaced mid-body must ALSO surface the uncertain 502.
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let err_post_body = turn
        .state
        .remote_registry
        .request_json_with_lease::<Value>(
            &remote,
            reqwest::Method::POST,
            "/api/truncated",
            &[],
            Some(json!({})),
        )
        .err()
        .expect("truncated POST body after child replacement must fail");
    assert_eq!(err_post_body.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        err_post_body.message,
        REMOTE_MUTATION_OUTCOME_UNKNOWN_AFTER_TRANSPORT_CHANGE
    );

    // 2b. Same post-header body read failure on a read-only GET remains a
    // retryable 409 Conflict.
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let err_get_body = turn
        .state
        .remote_registry
        .request_json_with_lease::<Value>(
            &remote,
            reqwest::Method::GET,
            "/api/truncated",
            &[],
            None,
        )
        .err()
        .expect("truncated GET body after child replacement must fail");
    assert_eq!(err_get_body.status, StatusCode::CONFLICT);
    assert_eq!(
        err_get_body.message,
        REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST
    );

    connection.stop_event_bridge();
    stop_servers.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_a));
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_b));
    server_a.join().unwrap();
    server_b.join().unwrap();
}

#[test]
fn ssh_startup_rejects_already_occupied_healthy_port_until_child_owns_forward() {
    use std::sync::atomic::AtomicUsize;

    // 1. Bind a real healthy TermAl-like HTTP listener in THIS process on an
    // occupied loopback port. Real OS socket-owner verification must recognize
    // our PID as the owner and reject an unrelated parked child PID.
    let impostor_listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("bind impostor listener");
    let occupied_port = impostor_listener.local_addr().unwrap().port();
    assert!(
        process_owns_ipv4_loopback_listener(std::process::id(), occupied_port),
        "OS socket-owner check must positively identify current process listener"
    );
    let probe_child = phase_sync::spawn_parked_child();
    assert!(
        !process_owns_ipv4_loopback_listener(probe_child.id(), occupied_port),
        "unrelated child PID must not be recognized as owner of occupied port"
    );
    {
        let mut child = probe_child;
        let _ = child.kill();
        let _ = child.wait();
    }

    // `allocate_remote_forward_port_lease_with` must deterministically reject
    // an occupied first candidate and return a lease on the next free candidate.
    let mut probed_candidates = Vec::new();
    let allocated = allocate_remote_forward_port_lease_with(|candidate| {
        probed_candidates.push(candidate);
        probed_candidates.len() > 1
    })
    .expect("allocator must return a lease on the next free candidate");
    assert_eq!(
        probed_candidates.len(),
        2,
        "allocator must reject the first occupied candidate and try the next one"
    );
    assert_ne!(probed_candidates[0], probed_candidates[1]);
    assert_eq!(allocated.port(), probed_candidates[1]);
    drop(allocated);

    // Spawn the impostor healthy listener that counts every connection it receives.
    let stop_impostor = Arc::new(AtomicBool::new(false));
    let impostor_requests = Arc::new(AtomicUsize::new(0));
    let stop_impostor_srv = Arc::clone(&stop_impostor);
    let impostor_requests_srv = Arc::clone(&impostor_requests);
    let impostor_server = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&impostor_listener, "r15 impostor listener");
            if stop_impostor_srv.load(Ordering::SeqCst) {
                break;
            }
            impostor_requests_srv.fetch_add(1, Ordering::SeqCst);
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"impostor-termal"}"#,
                );
            } else {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"impostor":true}"#,
                );
            }
        }
    });

    // Bind and drop a closed port for `connection.forwarded_port` so test-only
    // fallback healthcheck on `connection.forwarded_port` does not short-circuit
    // `ensure_available`, forcing the real `start_process` ->
    // `wait_for_remote_health` startup flow.
    let closed_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let state = test_app_state();
    let remote = RemoteConfig {
        id: "ssh-r15-occupied".to_owned(),
        name: "Occupied Startup Lab".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("203.0.113.31".to_owned()),
        port: Some(22),
        user: Some("greg".to_owned()),
    };
    create_test_remote_project(
        &state,
        &remote,
        "/remote/occupied",
        "Occupied Lab",
        "remote-r15",
    );
    insert_test_remote_connection(
        &state,
        &remote,
        closed_port,
        TestRemoteBridgeOwnership::RequestOnly,
    );
    let connection = state
        .remote_registry
        .connections
        .lock()
        .unwrap()
        .get(&remote.id)
        .cloned()
        .unwrap();

    // 2a. Staged startup on `occupied_port` (both ManagedServer and TunnelOnly
    // attempts) using the REAL OS `process_owns_ipv4_loopback_listener` check
    // and deterministic poll-count expiry (no sleeps): neither attempt may
    // publish the impostor or send it any request.
    let make_unowned_controls = || {
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_for_timeout = Arc::clone(&polls);
        let polls_for_step = Arc::clone(&polls);
        TestRemoteHealthControls {
            owns_forward: Box::new(|candidate| {
                process_owns_ipv4_loopback_listener(candidate.child_pid, candidate.forwarded_port)
            }),
            timed_out: Box::new(move || polls_for_timeout.load(Ordering::SeqCst) >= 2),
            on_poll: Box::new(move || {
                polls_for_step.fetch_add(1, Ordering::SeqCst);
            }),
        }
    };
    let _startup_guard = install_test_remote_ssh_startup(
        |_cmd| Ok(phase_sync::spawn_parked_child()),
        [occupied_port, occupied_port],
        [make_unowned_controls(), make_unowned_controls()],
    );
    let err = state
        .remote_registry
        .request_json::<Value>(
            &remote,
            reqwest::Method::POST,
            "/api/terminal/run",
            &[],
            Some(json!({"command": "echo should-not-hit-impostor", "workdir": "/remote/occupied"})),
        )
        .expect_err("occupied port owned by another process must fail startup closed");
    drop(_startup_guard);
    assert_eq!(err.status, StatusCode::BAD_GATEWAY);
    assert!(matches!(
        err.kind,
        Some(ApiErrorKind::RemoteConnectionUnavailable)
    ));
    assert_eq!(
        impostor_requests.load(Ordering::SeqCst),
        0,
        "startup must not probe or send mutations to an already-occupied listener it does not own"
    );
    assert!(
        connection.writer_process().is_none(),
        "failed unowned startup must not publish any writer process"
    );

    // 2b. Staged ownership transition: on poll 1 the listener is already
    // serving HTTP 200 ok:true while ownership is still false (zero traffic
    // sent on poll 1); once ownership becomes true on poll 2, healthcheck runs,
    // startup publishes the child, and the POST mutation succeeds.
    let owned_listener =
        std::net::TcpListener::bind("127.0.0.1:0").expect("bind owned target listener");
    let owned_port = owned_listener.local_addr().unwrap().port();
    let stop_owned = Arc::new(AtomicBool::new(false));
    let owned_health_hits = Arc::new(AtomicUsize::new(0));
    let owned_post_hits = Arc::new(AtomicUsize::new(0));
    let stop_owned_srv = Arc::clone(&stop_owned);
    let owned_health_srv = Arc::clone(&owned_health_hits);
    let owned_post_srv = Arc::clone(&owned_post_hits);
    let owned_server = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&owned_listener, "r15 owned listener");
            if stop_owned_srv.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                owned_health_srv.fetch_add(1, Ordering::SeqCst);
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"owned-termal"}"#,
                );
            } else if req.request_line.starts_with("POST /api/terminal/run ") {
                owned_post_srv.fetch_add(1, Ordering::SeqCst);
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"owned":true}"#,
                );
            } else {
                panic!("r15 owned server unexpected request: {}", req.request_line);
            }
        }
    });

    let poll_count = Arc::new(AtomicUsize::new(0));
    let poll_for_owns = Arc::clone(&poll_count);
    let poll_for_timeout = Arc::clone(&poll_count);
    let poll_for_step = Arc::clone(&poll_count);
    let health_hits_at_poll1 = Arc::clone(&owned_health_hits);
    let _transition_guard = install_test_remote_ssh_startup(
        |_cmd| Ok(phase_sync::spawn_parked_child()),
        [owned_port],
        [TestRemoteHealthControls {
            owns_forward: Box::new(move |_| poll_for_owns.load(Ordering::SeqCst) >= 1),
            timed_out: Box::new(move || poll_for_timeout.load(Ordering::SeqCst) >= 3),
            on_poll: Box::new(move || {
                // Before transitioning ownership on poll 1, verify no health
                // request reached the listener while unowned.
                assert_eq!(
                    health_hits_at_poll1.load(Ordering::SeqCst),
                    0,
                    "health probe must wait until forward ownership is true"
                );
                poll_for_step.fetch_add(1, Ordering::SeqCst);
            }),
        }],
    );
    let response = state
        .remote_registry
        .request_json::<Value>(
            &remote,
            reqwest::Method::POST,
            "/api/terminal/run",
            &[],
            Some(json!({"command": "echo owned", "workdir": "/remote/occupied"})),
        )
        .expect("startup should publish and send once forward ownership is proven");
    drop(_transition_guard);
    assert_eq!(response, json!({"owned": true}));
    assert_eq!(poll_count.load(Ordering::SeqCst), 1);
    assert_eq!(owned_health_hits.load(Ordering::SeqCst), 1);
    assert_eq!(owned_post_hits.load(Ordering::SeqCst), 1);
    assert!(
        connection.writer_process().is_some(),
        "proven startup must publish the new writer process"
    );

    connection.stop_event_bridge();
    stop_impostor.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", occupied_port));
    impostor_server.join().unwrap();
    stop_owned.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", owned_port));
    owned_server.join().unwrap();
}

#[test]
fn superseded_ssh_bridge_cleanup_preserves_replacement_child_continuity_and_inflight_mutation() {
    let (turn, _worktree) = ordinary_carried_turn("r17-bridge-cleanup-fence");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    let remote = proxy.connection.config();

    let listener_a = std::net::TcpListener::bind("127.0.0.1:0").expect("bind child A listener");
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = std::net::TcpListener::bind("127.0.0.1:0").expect("bind child B listener");
    let port_b = listener_b.local_addr().unwrap().port();

    crate::tests::insert_test_remote_connection(
        &turn.state,
        &remote,
        port_a,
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
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let child_a_token = connection
        .writer_process()
        .expect("child A token before bridge start");

    // Seed an initial `SessionCreated` delta on child A (revision 5) so child A
    // establishes a live watermark (`remote_applied_revisions = 5`) on the
    // proxy without removing it or needing follow-up hydration.
    let watermark_delta_json = {
        let inner = turn.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&proxy.session_id).unwrap();
        let mut summary =
            crate::tests::test_state_session_summary_from_session(&inner.sessions[idx].session);
        summary.id = PROXY_UPSTREAM_SESSION.to_owned();
        summary.remote_id = None;
        serde_json::to_string(&DeltaEvent::SessionCreated {
            revision: 5,
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            session: summary,
        })
        .unwrap()
    };
    // Child B's mutation returns revision 1 (lower than child A's old watermark
    // 5) to prove replacement resets child A's stale watermark cleanly without
    // disturbing child B's own `state_continuity_generation`.
    let marker_response_json = serde_json::to_string(&ConversationMarkerResponse {
        revision: 1,
        marker: ConversationMarker {
            id: "marker-r17-b".to_owned(),
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            kind: ConversationMarkerKind::Decision,
            name: "Decision R17".to_owned(),
            body: Some("Committed through child B".to_owned()),
            color: "#3b82f6".to_owned(),
            message_id: "msg-r17-watermark".to_owned(),
            message_index_hint: 0,
            end_message_id: None,
            end_message_index_hint: None,
            created_at: "17:01:00".to_owned(),
            updated_at: "17:01:00".to_owned(),
            created_by: ConversationMarkerAuthor::User,
        },
        session_mutation_stamp: Some(1),
        server_instance_id: "remote-test-b".to_owned(),
    })
    .unwrap();

    let stop_servers = Arc::new(AtomicBool::new(false));
    let (send_stale_output_limit_tx, send_stale_output_limit_rx) = std::sync::mpsc::channel();
    let (b_inflight_tx, b_inflight_rx) = std::sync::mpsc::channel();
    let (allow_b_reply_tx, allow_b_reply_rx) = std::sync::mpsc::channel();
    let (bridge_exited_tx, bridge_exited_rx) = std::sync::mpsc::channel();

    let stop_a = Arc::clone(&stop_servers);
    let server_a = std::thread::spawn(move || {
        use std::io::Write;

        let mut sse_rx = Some(send_stale_output_limit_rx);
        loop {
            let mut stream = accept_test_connection(&listener_a, "r17 child A");
            if stop_a.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-a"}"#,
                );
            } else if req
                .request_line
                .starts_with("GET /api/events?nativeOnly=1 ")
            {
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                stream.write_all(headers.as_bytes()).unwrap();
                stream
                    .write_all(format!("event: delta\ndata: {watermark_delta_json}\n\n").as_bytes())
                    .unwrap();
                stream.flush().unwrap();
                if let Some(rx) = sse_rx.take() {
                    rx.recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
                        .expect("signal to emit stale outputLimit on child A");
                }
                let _ = stream.write_all(b"event: outputLimit\ndata: {}\n\n");
                let _ = stream.flush();
                drop(stream);
            } else {
                panic!("r17 child A unexpected request: {}", req.request_line);
            }
        }
    });

    let stop_b = Arc::clone(&stop_servers);
    let server_b = std::thread::spawn(move || {
        let mut inflight_tx = Some(b_inflight_tx);
        let mut reply_rx = Some(allow_b_reply_rx);
        loop {
            let mut stream = accept_test_connection(&listener_b, "r17 child B");
            if stop_b.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-test-b"}"#,
                );
            } else if req.request_line.starts_with("POST /api/sessions/")
                && req.request_line.contains("/markers ")
            {
                if let Some(tx) = inflight_tx.take() {
                    tx.send(()).unwrap();
                }
                if let Some(rx) = reply_rx.take() {
                    rx.recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
                        .expect("release child B marker reply after stale A worker exits");
                }
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    &marker_response_json,
                );
            } else {
                panic!("r17 child B unexpected request: {}", req.request_line);
            }
        }
    });

    // Wait deterministically for child A's rev-5 delta broadcast so its
    // watermark is committed in `StateInner` before replacement.
    let mut delta_rx = turn.state.subscribe_delta_events();
    connection.spawn_claimed_event_bridge(
        turn.state.remote_registry.client.client().clone(),
        turn.state.clone(),
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let expected_session_id = proxy.session_id.clone();
    rt.block_on(async {
        tokio::time::timeout(TEST_PHASE_DEADLOCK_GUARD, async {
            loop {
                match delta_rx.recv().await {
                    Ok(payload) if payload.contains(&expected_session_id) => break,
                    Ok(_) => continue,
                    Err(err) => panic!("delta broadcast closed before rev 5 applied: {err}"),
                }
            }
        })
        .await
        .expect("child A rev 5 delta must finish applying");
    });
    assert_eq!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .remote_applied_revisions
            .get(&remote.id),
        Some(&5),
        "child A bridge must establish revision watermark 5 before replacement"
    );

    // Replace child A with child B on the same still-current `RemoteConnection`
    // while child A's SSE worker is still running, and mark shutdown so child
    // A's worker exits cleanly immediately after running its cleanup path.
    turn.state
        .remote_registry
        .set_test_on_remote_bridge_exit(move || {
            bridge_exited_tx.send(()).unwrap();
        });
    connection
        .event_bridge_shutdown
        .store(true, Ordering::SeqCst);
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_b)));

    // Start a real state-localizing mutation through live child B and pause it
    // mid-flight on `listener_b`.
    let state_for_b = turn.state.clone();
    let proxy_id_for_b = proxy.session_id.clone();
    let b_mutation = std::thread::spawn(move || {
        state_for_b.create_conversation_marker(
            &proxy_id_for_b,
            CreateConversationMarkerRequest {
                kind: ConversationMarkerKind::Decision,
                name: "Decision R17".to_owned(),
                body: Some("Committed through child B".to_owned()),
                color: "#3b82f6".to_owned(),
                message_id: "msg-r17-watermark".to_owned(),
                end_message_id: None,
            },
        )
    });
    b_inflight_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("child B mutation must be in flight");
    let continuity_during_b = connection
        .state_continuity_generation
        .load(Ordering::SeqCst);

    // Emit the stale `outputLimit` control frame on child A's full worker and
    // wait until the worker completes its rejection + cleanup path and exits.
    send_stale_output_limit_tx.send(()).unwrap();
    bridge_exited_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("child A bridge worker must reject stale outputLimit, run cleanup, and exit");

    assert!(
        !connection.output_limited(),
        "stale child A outputLimit through full worker must not latch outputLimit on child B"
    );
    assert_eq!(
        connection
            .state_continuity_generation
            .load(Ordering::SeqCst),
        continuity_during_b,
        "stale child A full-worker cleanup must not advance child B's state_continuity_generation"
    );
    // Pre-open / send-failure cleanup variants with stale token or None while
    // child B is installed must also leave child B's continuity untouched.
    assert!(
        turn.state
            .clear_remote_bridge_continuity_if_current_for_writer(
                &remote,
                &connection,
                Some(&child_a_token),
            )
    );
    assert!(
        turn.state
            .clear_remote_bridge_continuity_if_current_for_writer(&remote, &connection, None,)
    );
    assert_eq!(
        connection
            .state_continuity_generation
            .load(Ordering::SeqCst),
        continuity_during_b,
        "stale pre-open/send-failure cleanup must not advance child B's state_continuity_generation"
    );

    // Release child B's in-flight mutation reply (revision 1 < child A's stale
    // watermark 5) and confirm it localizes cleanly without 502.
    allow_b_reply_tx.send(()).unwrap();
    let marker_response = b_mutation
        .join()
        .unwrap()
        .expect("child B in-flight mutation must succeed despite stale child A worker cleanup");
    assert_eq!(marker_response.marker.name, "Decision R17");
    assert_eq!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .remote_applied_revisions
            .get(&remote.id),
        Some(&1),
        "child B must reset child A's stale watermark 5 and record its own revision 1"
    );

    connection.stop_event_bridge();
    stop_servers.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_a));
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_b));
    server_a.join().unwrap();
    server_b.join().unwrap();
}

#[test]
fn remote_replacement_child_lower_revision_prompt_reply_syncs_watermarks_and_marks_overlap() {
    let (turn, worktree) = ordinary_carried_turn("r18-m1-prompt");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, false);
    let remote = proxy.connection.config();
    let connection = Arc::clone(&proxy.connection);
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);

    // Child A established a high revision watermark (100) before remote restart.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.note_remote_applied_revision(&remote.id, 100);
        inner
            .remote_snapshot_applied_revisions
            .insert(remote.id.clone(), 100);
    }

    // Bind mock server B for replacement child B (foreign=false) returning a
    // lower-revision (1 < 100) StateResponse with Active status on prompt send.
    let listener_b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    let mut active_summary = {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        AppState::wire_session_summary_from_record(
            &turn.state.server_instance_id,
            &inner.sessions[index],
        )
    };
    active_summary.id = PROXY_UPSTREAM_SESSION.to_owned();
    active_summary.remote_id = None;
    active_summary.status = SessionStatus::Active;
    active_summary.message_count += 1;
    active_summary.preview = "Prompt through child B after restart".to_owned();
    let reply_state = StateResponse {
        revision: 1,
        server_instance_id: "remote-r18-b".to_owned(),
        projects: Vec::new(),
        orchestrators: Vec::new(),
        sessions: vec![active_summary],
        ..turn.state.snapshot()
    };
    let reply_json = serde_json::to_string(&reply_state).unwrap();

    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_b = Arc::clone(&stop_server);
    let server_b = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&listener_b, "r18 child B prompt");
            if stop_b.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-r18-b"}"#,
                );
            } else if req.request_line.starts_with("POST /api/sessions/")
                && req.request_line.contains("/messages ")
            {
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    &reply_json,
                );
            } else {
                panic!("r18 child B unexpected request: {}", req.request_line);
            }
        }
    });

    // Replace child A with child B while SSE stays paused (no bridge frame).
    connection.set_test_process(Some(test_remote_process_handle_on_port(false, port_b)));
    assert!(
        !connection.is_continuity_synced(),
        "replacement child B must start with unsynced continuity generation"
    );

    ordinary_launch_gate(&turn, &worktree, false);

    turn.state
        .proxy_remote_turn_dispatch_with_origin(
            &proxy.session_id,
            SendMessageRequest {
                text: "run through child B".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
            None,
        )
        .expect("prompt reply through replacement child B must succeed");

    assert!(
        connection.is_continuity_synced(),
        "prompt reply admission must atomically synchronize continuity generation"
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.remote_applied_revisions.get(&remote.id),
            Some(&1),
            "replacement child B lower-revision prompt reply must clear stale watermark 100 and record 1"
        );
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        assert_eq!(inner.sessions[index].session.status, SessionStatus::Active);
        assert_eq!(
            inner.sessions[index].session.preview,
            "Prompt through child B after restart"
        );
    }

    assert!(
        turn.record(|record| record.engram.carried_checks[0].fence.is_some()),
        "unproven replacement child B prompt reply must mark open central checks instead of skipping as stale"
    );

    stop_server.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_b));
    server_b.join().unwrap();
}

#[test]
fn remote_child_replacement_during_snapshot_apply_does_not_certify_successor_generation() {
    let (turn, _worktree) = ordinary_carried_turn("r18-m2-atomic");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, false);
    let remote = proxy.connection.config();
    let connection = Arc::clone(&proxy.connection);
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);

    let child_a_token = connection
        .writer_process()
        .expect("child A must be installed");
    let gen_a = connection
        .state_continuity_generation
        .load(Ordering::SeqCst);
    assert!(connection.is_continuity_synced());

    // Simulate child B replacing child A right after child A's atomic
    // `admit_and_sync_writer_process_locked` finishes while `StateInner` is
    // still held. Child A's snapshot apply must NOT certify child B's new
    // continuity generation.
    let conn_for_hook = Arc::clone(&connection);
    turn.state
        .remote_registry
        .set_test_after_remote_writer_admission(move || {
            conn_for_hook.set_test_process(Some(test_remote_process_handle(false)));
        });

    let base_summary = {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        let mut summary = AppState::wire_session_summary_from_record(
            &turn.state.server_instance_id,
            &inner.sessions[index],
        );
        summary.id = PROXY_UPSTREAM_SESSION.to_owned();
        summary.remote_id = None;
        summary
    };
    let mut snap_a_summary = base_summary.clone();
    snap_a_summary.preview = "Snapshot from child A rev 100".to_owned();
    let snap_a = StateResponse {
        revision: 100,
        server_instance_id: "remote-r18-a".to_owned(),
        projects: Vec::new(),
        orchestrators: Vec::new(),
        sessions: vec![snap_a_summary],
        ..turn.state.snapshot()
    };
    turn.state
        .apply_remote_state_snapshot_for_bridge(
            &remote,
            &connection,
            Some(&child_a_token),
            snap_a,
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
        .expect("child A admitted before replacement completes its snapshot apply");

    let gen_b = connection
        .state_continuity_generation
        .load(Ordering::SeqCst);
    assert!(gen_b > gen_a, "replacement child B must advance generation");
    assert_eq!(
        connection
            .synced_continuity_generation
            .load(Ordering::SeqCst),
        gen_a,
        "child A must never certify replacement child B's continuity generation"
    );
    assert_eq!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .remote_applied_revisions
            .get(&remote.id),
        Some(&100)
    );

    // Child B's first lower-revision snapshot (rev 1 < 100) must detect the
    // unsynced generation, clear child A's rev 100 watermark, apply rev 1, and
    // synchronize `synced_continuity_generation` to `gen_b`.
    let child_b_token = connection
        .writer_process()
        .expect("child B must be installed");
    let mut snap_b_summary = base_summary;
    snap_b_summary.preview = "Snapshot from child B rev 1".to_owned();
    let snap_b = StateResponse {
        revision: 1,
        server_instance_id: "remote-r18-b".to_owned(),
        projects: Vec::new(),
        orchestrators: Vec::new(),
        sessions: vec![snap_b_summary],
        ..turn.state.snapshot()
    };
    turn.state
        .apply_remote_state_snapshot_for_bridge(
            &remote,
            &connection,
            Some(&child_b_token),
            snap_b,
            RemoteSnapshotApplyMode::GateBySnapshotRevision,
        )
        .expect("child B lower-revision snapshot must clear child A watermark and apply");

    assert_eq!(
        connection
            .synced_continuity_generation
            .load(Ordering::SeqCst),
        gen_b
    );
    let inner = turn.state.inner.lock().unwrap();
    assert_eq!(inner.remote_applied_revisions.get(&remote.id), Some(&1));
    let index = inner.find_session_index(&proxy.session_id).unwrap();
    assert_eq!(
        inner.sessions[index].session.preview,
        "Snapshot from child B rev 1"
    );
}

#[test]
fn remote_sse_fallback_fences_stale_child_and_resets_fallback_cache_for_replacement() {
    use std::sync::atomic::AtomicUsize;

    let (turn, _worktree) = ordinary_carried_turn("r18-m3-fallback");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    let remote = proxy.connection.config();
    let connection = Arc::clone(&proxy.connection);
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);

    let listener_a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    let listener_c = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_c = listener_c.local_addr().unwrap().port();

    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_a)));
    let child_a_token = connection.writer_process().unwrap();
    let gen_a = connection
        .state_continuity_generation
        .load(Ordering::SeqCst);

    let base_summary = {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        let mut summary = AppState::wire_session_summary_from_record(
            &turn.state.server_instance_id,
            &inner.sessions[index],
        );
        summary.id = PROXY_UPSTREAM_SESSION.to_owned();
        summary.remote_id = None;
        summary
    };
    let mut state_a_summary = base_summary.clone();
    state_a_summary.preview = "Stale fallback state from child A rev 100".to_owned();
    let state_a = StateResponse {
        revision: 100,
        server_instance_id: "remote-r18-fb-a".to_owned(),
        projects: Vec::new(),
        orchestrators: Vec::new(),
        sessions: vec![state_a_summary],
        ..turn.state.snapshot()
    };
    let state_a_json = serde_json::to_string(&state_a).unwrap();
    let state_b_json = state_a_json.clone();

    let mut state_c_summary = base_summary;
    state_c_summary.preview = "Recovered via child C fallback rev 1".to_owned();
    let state_c = StateResponse {
        revision: 1,
        server_instance_id: "remote-r18-fb-c".to_owned(),
        projects: Vec::new(),
        orchestrators: Vec::new(),
        sessions: vec![state_c_summary],
        ..turn.state.snapshot()
    };
    let state_c_json = serde_json::to_string(&state_c).unwrap();

    let stop_servers = Arc::new(AtomicBool::new(false));
    let conn_for_a = Arc::clone(&connection);
    let stop_a = Arc::clone(&stop_servers);
    let state_a_hits = Arc::new(AtomicUsize::new(0));
    let state_a_hits_srv = Arc::clone(&state_a_hits);
    let server_a = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&listener_a, "r18 fallback A");
            if stop_a.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-r18-fb-a"}"#,
                );
            } else if req.request_line.starts_with("GET /api/state") {
                state_a_hits_srv.fetch_add(1, Ordering::SeqCst);
                // Replace child A with child B while child A's fallback
                // `/api/state` fetch is in flight!
                conn_for_a.set_test_process(Some(test_remote_process_handle_on_port(true, port_b)));
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    &state_a_json,
                );
            } else {
                panic!("r18 fallback A unexpected request: {}", req.request_line);
            }
        }
    });

    let stop_b = Arc::clone(&stop_servers);
    let state_b_hits = Arc::new(AtomicUsize::new(0));
    let state_b_hits_srv = Arc::clone(&state_b_hits);
    let server_b = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&listener_b, "r18 fallback B");
            if stop_b.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-r18-fb-b"}"#,
                );
            } else if req.request_line.starts_with("GET /api/state") {
                state_b_hits_srv.fetch_add(1, Ordering::SeqCst);
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    &state_b_json,
                );
            } else {
                panic!("r18 fallback B unexpected request: {}", req.request_line);
            }
        }
    });

    let stop_c = Arc::clone(&stop_servers);
    let state_c_hits = Arc::new(AtomicUsize::new(0));
    let state_c_hits_srv = Arc::clone(&state_c_hits);
    let server_c = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&listener_c, "r18 fallback C");
            if stop_c.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-r18-fb-c"}"#,
                );
            } else if req.request_line.starts_with("GET /api/state") {
                state_c_hits_srv.fetch_add(1, Ordering::SeqCst);
                write_test_http_response(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    &state_c_json,
                );
            } else {
                panic!("r18 fallback C unexpected request: {}", req.request_line);
            }
        }
    });

    // Part A: Child A's fallback envelope at rev 100 races with child B
    // replacing child A during `/api/state`. Must fail closed without applying
    // rev 100 or poisoning child B's fallback cache.
    let mut fb_a_payload = serde_json::to_value(&state_a).unwrap();
    fb_a_payload["_sseFallback"] = Value::Bool(true);
    let fb_a_data = vec![serde_json::to_string(&fb_a_payload).unwrap()];
    let mut recovery_a =
        RemoteEventStreamRecovery::with_writer_process(Some(child_a_token.clone()));
    let err_mid_flight = dispatch_remote_event_with_recovery_and_authority(
        &turn.state,
        &remote.id,
        Some((&remote, &connection)),
        "state",
        &fb_a_data,
        &mut recovery_a,
    )
    .expect_err("fallback resync interrupted by child replacement must fail closed");
    assert!(
        err_mid_flight
            .to_string()
            .contains(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST),
        "unexpected error: {err_mid_flight:#}"
    );
    assert_eq!(state_a_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state_b_hits.load(Ordering::SeqCst), 0);
    assert!(
        !turn
            .state
            .should_skip_remote_sse_fallback_resync(&remote.id, 1),
        "rejected child A fallback must not poison fallback cache"
    );
    assert_eq!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .remote_applied_revisions
            .get(&remote.id),
        None
    );

    // Part B: A buffered child A fallback arriving AFTER child B is installed
    // must be rejected before hitting `/api/state`, and direct
    // `note_remote_sse_fallback_resync_for_bridge` for stale child A must also
    // fail closed.
    let err_after_replace = dispatch_remote_event_with_recovery_and_authority(
        &turn.state,
        &remote.id,
        Some((&remote, &connection)),
        "state",
        &fb_a_data,
        &mut recovery_a,
    )
    .expect_err("stale child A fallback after replacement must be rejected");
    assert!(
        err_after_replace
            .to_string()
            .contains(REMOTE_CONNECTION_CHANGED_BEFORE_REQUEST)
    );
    assert_eq!(
        state_b_hits.load(Ordering::SeqCst),
        0,
        "stale child A fallback must not issue /api/state through replacement child B"
    );
    let note_err = turn
        .state
        .note_remote_sse_fallback_resync_for_bridge(
            &remote,
            &connection,
            Some(&child_a_token),
            Some(gen_a),
            100,
        )
        .expect_err("stale child A must not record fallback watermark");
    assert_eq!(note_err.status, StatusCode::CONFLICT);

    // Part C: Pre-seed a high fallback cache (100) and applied watermark (100)
    // under child B, then replace child B with child C (bumping continuity
    // generation). Child C's very first lower-revision fallback (rev 1 < 100)
    // must reset the stale fallback cache, fetch `/api/state` from child C,
    // update local state, and record rev 1.
    let child_b_token = connection.writer_process().unwrap();
    let gen_b = connection
        .state_continuity_generation
        .load(Ordering::SeqCst);
    turn.state
        .note_remote_sse_fallback_resync_for_bridge(
            &remote,
            &connection,
            Some(&child_b_token),
            Some(gen_b),
            100,
        )
        .expect("live child B may record its fallback watermark");
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.note_remote_applied_revision(&remote.id, 100);
    }
    connection.set_test_process(Some(test_remote_process_handle_on_port(true, port_c)));
    let child_c_token = connection.writer_process().unwrap();
    let mut fb_c_payload = serde_json::to_value(&state_c).unwrap();
    fb_c_payload["_sseFallback"] = Value::Bool(true);
    let fb_c_data = vec![serde_json::to_string(&fb_c_payload).unwrap()];
    let mut recovery_c = RemoteEventStreamRecovery::with_writer_process(Some(child_c_token));
    dispatch_remote_event_with_recovery_and_authority(
        &turn.state,
        &remote.id,
        Some((&remote, &connection)),
        "state",
        &fb_c_data,
        &mut recovery_c,
    )
    .expect("child C first lower-revision fallback must clear child B cache and resync");

    assert_eq!(state_c_hits.load(Ordering::SeqCst), 1);
    assert!(
        turn.state
            .should_skip_remote_sse_fallback_resync(&remote.id, 1)
    );
    assert!(
        !turn
            .state
            .should_skip_remote_sse_fallback_resync(&remote.id, 2),
        "fallback cache must hold child C's rev 1, not child B's stale rev 100"
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(inner.remote_applied_revisions.get(&remote.id), Some(&1));
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        assert_eq!(
            inner.sessions[index].session.preview,
            "Recovered via child C fallback rev 1"
        );
    }

    stop_servers.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_a));
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_b));
    let _ = std::net::TcpStream::connect(("127.0.0.1", port_c));
    server_a.join().unwrap();
    server_b.join().unwrap();
    server_c.join().unwrap();
}

#[test]
fn replaced_ssh_child_forward_port_cannot_be_recycled_to_successor_during_inflight_post() {
    use std::sync::atomic::AtomicUsize;

    let (turn, _worktree) = ordinary_carried_turn("r19-m1-port-pin");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, false);
    let connection = Arc::clone(&proxy.connection);
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);

    // Reserve two distinct loopback ports and release their probe listeners so
    // both candidates start OS-free in a tiny 2-port injected pool.
    let probe_a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_a = probe_a.local_addr().unwrap().port();
    let probe_b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_b = probe_b.local_addr().unwrap().port();
    assert_ne!(port_a, port_b);
    drop(probe_a);
    drop(probe_b);

    let pool = [port_a, port_b];
    let lease_a = allocate_remote_forward_port_lease_from_candidates(&pool, |candidate| {
        std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, candidate)).is_ok()
    })
    .expect("child A must allocate first free candidate port_a");
    assert_eq!(lease_a.port(), port_a);

    let listener_a = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port_a)).unwrap();
    let stop_a = Arc::new(AtomicBool::new(false));
    let stop_a_srv = Arc::clone(&stop_a);
    let a_posts = Arc::new(AtomicUsize::new(0));
    let a_posts_srv = Arc::clone(&a_posts);
    let server_a = std::thread::spawn(move || {
        loop {
            let mut stream = accept_test_connection(&listener_a, "r19 child A");
            if stop_a_srv.load(Ordering::SeqCst) {
                break;
            }
            let req = read_test_http_request(&mut stream);
            if req.request_line.starts_with("GET /api/health ") {
                write_test_http_response_peer_may_abandon(
                    &mut stream,
                    StatusCode::OK,
                    "application/json",
                    r#"{"ok":true,"serverInstanceId":"remote-r19-a"}"#,
                );
            } else {
                a_posts_srv.fetch_add(1, Ordering::SeqCst);
                write_test_http_response(
                    &mut stream,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "application/json",
                    r#"{"error":"unexpected post to child A"}"#,
                );
            }
        }
    });

    connection.set_test_process(Some(test_remote_process_handle_with_port_lease(
        false, lease_a,
    )));

    let stop_b = Arc::new(AtomicBool::new(false));
    let b_posts = Arc::new(AtomicUsize::new(0));
    let (b_server_tx, b_server_rx) = std::sync::mpsc::channel();
    let conn_for_hook = Arc::clone(&connection);
    let stop_a_hook = Arc::clone(&stop_a);
    let stop_b_hook = Arc::clone(&stop_b);
    let b_posts_hook = Arc::clone(&b_posts);

    // Pause AFTER the final pre-dispatch writer check pins child A's port
    // lease and BEFORE `request.send()` dials `127.0.0.1:port_a`.
    turn.state
        .remote_registry
        .set_test_after_remote_request_writer_pin(move || {
            // Retire child A and close its listener completely so `port_a` is
            // OS-free at the socket layer.
            conn_for_hook.disconnect();
            stop_a_hook.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port_a));
            server_a.join().unwrap();

            // Exercise the exact production allocator (`allocate_remote_forward_port_lease`,
            // shared by both `RemoteConnection::start_process` and Federation's
            // `federation_serve_peer`) with a single-port pool `[port_a]` that
            // is OS-free but still leased by the in-flight POST. Every caller
            // must fail closed instead of recycling `port_a`.
            {
                let _single_pool_guard = install_test_remote_forward_port_pool(vec![port_a]);
                let exhausted = allocate_remote_forward_port_lease();
                assert!(
                    exhausted.is_err(),
                    "production allocator must fail closed instead of recycling pinned port_a"
                );
            }

            // With the 2-port pool `[port_a, port_b]` starting at `port_a`,
            // the production allocator must skip pinned `port_a` and lease `port_b`.
            let lease_b = {
                let _two_pool_guard = install_test_remote_forward_port_pool(pool.to_vec());
                allocate_remote_forward_port_lease()
                    .expect("replacement child B must allocate unpinned port_b")
            };
            assert_eq!(
                lease_b.port(),
                port_b,
                "replacement child B must not recycle port_a while child A's POST is dialing"
            );

            let listener_b =
                std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port_b)).unwrap();
            let stop_b_srv = Arc::clone(&stop_b_hook);
            let b_posts_srv = Arc::clone(&b_posts_hook);
            let server_b = std::thread::spawn(move || {
                loop {
                    let mut stream = accept_test_connection(&listener_b, "r19 child B");
                    if stop_b_srv.load(Ordering::SeqCst) {
                        break;
                    }
                    let req = read_test_http_request(&mut stream);
                    if req.request_line.starts_with("GET /api/health ") {
                        write_test_http_response_peer_may_abandon(
                            &mut stream,
                            StatusCode::OK,
                            "application/json",
                            r#"{"ok":true,"serverInstanceId":"remote-r19-b"}"#,
                        );
                    } else {
                        b_posts_srv.fetch_add(1, Ordering::SeqCst);
                        write_test_http_response(
                            &mut stream,
                            StatusCode::OK,
                            "application/json",
                            r#"{"ok":true}"#,
                        );
                    }
                }
            });
            conn_for_hook.set_test_process(Some(test_remote_process_handle_with_port_lease(
                false, lease_b,
            )));
            b_server_tx.send(server_b).unwrap();
        });

    let err = turn
        .state
        .proxy_remote_turn_dispatch_with_origin(
            &proxy.session_id,
            SendMessageRequest {
                text: "must not reach replacement child B".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
            None,
        )
        .expect_err("POST whose child was retired before dial must fail closed");
    assert_eq!(
        err.status,
        StatusCode::CONFLICT,
        "connect failure to retired child A's unrecycled port must report 409 conflict: {err:?}"
    );
    assert_eq!(
        b_posts.load(Ordering::SeqCst),
        0,
        "replacement child B must receive zero POSTs"
    );
    assert_eq!(
        a_posts.load(Ordering::SeqCst),
        0,
        "retired child A must receive zero POSTs"
    );

    // Once the failed POST returns and drops its dial port lease, `port_a`
    // must be cleanly released back to the production allocator.
    let reallocated = {
        let _single_pool_guard = install_test_remote_forward_port_pool(vec![port_a]);
        allocate_remote_forward_port_lease()
            .expect("port_a must be released once the in-flight POST returns")
    };
    assert_eq!(reallocated.port(), port_a);
    // While `reallocated` is held (e.g., by a Federation peer / RPC client),
    // another production allocation on `[port_a]` must again fail closed until
    // the final clone drops.
    {
        let _single_pool_guard = install_test_remote_forward_port_pool(vec![port_a]);
        let lease_clone = Arc::clone(&reallocated);
        drop(reallocated);
        assert!(
            allocate_remote_forward_port_lease().is_err(),
            "shared port lease must stay reserved while any Arc clone is alive"
        );
        drop(lease_clone);
        let reacquired = allocate_remote_forward_port_lease()
            .expect("port_a must become free once final lease clone drops");
        assert_eq!(reacquired.port(), port_a);
    }

    let server_b = b_server_rx
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("server B handle");
    connection.disconnect();
    stop_b.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port_b));
    server_b.join().unwrap();
}
