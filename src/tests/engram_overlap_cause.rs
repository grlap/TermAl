// Owns the tests of what may overlap a check at its launch and why the holder
// is told it did: another session in a turn counts only where it may write,
// a session whose worktree was not yet resolved is resolved before it is
// counted, a read-only delegation child never counts, and the refusal names
// the session or command that made it. Another command of the holder's own
// session overlaps its open check only where it may write: one that only
// reads, or one placed in another worktree, leaves the check as it was.
// Does not own the carried gate's other refusals
// (src/tests/engram_carried_checks.rs, whose fixture and helpers this child
// module uses) or the other in-turn check tests
// (src/tests/engram_turn_checks.rs). New module.
use super::*;

// Record the real command events and inspect the owner's dropped-launch
// custody. This fixture never settles a check or manufactures verification.
fn record_overlapping_launch(turn: &EOCheckedTurn, worktree: &FsPath) {
    let cwd = reported_directory(worktree);
    let mut recorder = turn.recorder();
    recorder
        .command_started_in("gate", GATE, Some(GATE), Some(&cwd))
        .unwrap();
    turn.wait_for_snapshots();
    recorder
        .command_completed_with_exit(
            "gate",
            GATE,
            "STARTED",
            CommandStatus::Success,
            EngramCommandExit::NotFinished,
        )
        .unwrap();
    turn.wait_for_snapshots();
    turn.record(|record| {
        assert!(record.engram.carried_checks.is_empty());
        let line = record
            .engram
            .pending_source_root_line
            .as_deref()
            .expect("the drop is disclosed");
        assert!(
            line.contains("another command or another writable session"),
            "{line}"
        );
    });
    assert_ordinary_turn_has_no_native_requests(turn);
}

/// A read-only reviewer child of the holder, working in `worktree` and in a
/// turn, with a command still running there that only reads.
fn read_only_child_reading_in(turn: &EOCheckedTurn, worktree: &FsPath) -> String {
    let (_, child) = install_required_review_delegation(&turn.state, &turn.session_id);
    let cwd = fs::canonicalize(worktree)
        .expect("the worktree canonicalizes")
        .to_string_lossy()
        .into_owned();
    {
        let mut inner = turn.state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&child).expect("child session");
        inner.sessions[index].session.workdir = cwd.clone();
    }
    turn.state.note_engram_session_worktree_off_lock(&child);
    set_status(turn, &child, SessionStatus::Active);
    SessionRecorder::new(turn.state.clone(), child.clone())
        .command_started_in("child-read", "git diff", Some("git diff"), Some(&cwd))
        .expect("the child's command should record");
    child
}

fn set_status(turn: &EOCheckedTurn, session_id: &str, status: SessionStatus) {
    let mut inner = turn.state.inner.lock().expect("state mutex poisoned");
    let index = inner.find_session_index(session_id).expect("session");
    inner.sessions[index].session.status = status;
}

fn session_name(turn: &EOCheckedTurn, session_id: &str) -> String {
    let inner = turn.state.inner.lock().expect("state mutex poisoned");
    let index = inner.find_session_index(session_id).expect("session");
    inner.sessions[index].session.name.clone()
}

#[test]
fn a_lone_launch_beside_a_reading_read_only_child_is_carried() {
    // The reviewers of a change read the worktree its gate runs in; they
    // cannot write, so they overlap nothing, nor do the watcher's changes in
    // directories it ignores.
    let (turn, worktree) = ordinary_carried_turn("overlap-read-only-child");
    read_only_child_reading_in(&turn, &worktree);
    ordinary_launch_gate(&turn, &worktree, false);
    assert_eq!(
        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
        None
    );
    let canonical = normalize_user_facing_path(
        &fs::canonicalize(&worktree).expect("the worktree canonicalizes"),
    );
    let scopes = [WorkspaceFileWatchScope {
        root_path: canonical.clone(),
        session_id: Some(turn.session_id.clone()),
    }];
    // Build output under target/ and root .tmp/ scratch are ignored at watcher
    // ingress (no UI publication) and never fence the carried gate.
    for ignored in [
        canonical.join("target").join("debug").join("termal.d"),
        canonical.join(".tmp").join("reviewer.log"),
    ] {
        let event = NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Content,
        )))
        .add_path(ignored);
        assert!(
            turn.state
                .process_workspace_watch_event(&event, &scopes)
                .is_empty()
        );
    }
    assert_eq!(
        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
        None
    );
}

#[test]
fn a_writable_session_in_a_turn_elsewhere_not_yet_resolved_leaves_a_lone_launch_carried() {
    // A writable session in a turn whose worktree TermAl has not resolved
    // (one whose session state was rebuilt, say) is resolved before it is
    // counted, so its turn in another worktree overlaps nothing here. The
    // read-only child reading in this worktree overlaps nothing either.
    let (turn, worktree) = ordinary_carried_turn("overlap-unresolved-elsewhere");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let elsewhere = sibling_worktree(&turn, "overlap-unresolved-elsewhere-sibling");
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &elsewhere);
    set_status(&turn, &other, SessionStatus::Active);
    read_only_child_reading_in(&turn, &worktree);
    ordinary_launch_gate(&turn, &worktree, false);
    assert_eq!(
        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
        None
    );
}

const FOREIGN_WORKDIR: &str = "/termal-fixture-other-host/checkout";
// This ID is also the one served by the shared remote HTTP fixture.
const PROXY_UPSTREAM_SESSION: &str = "remote-session-1";

struct ProxyWriter {
    session_id: String,
    connection: Arc<RemoteConnection>,
}

impl Drop for ProxyWriter {
    fn drop(&mut self) {
        self.connection.disconnect();
    }
}

fn test_remote_process_handle_on_port(
    foreign_ssh_peer: bool,
    forwarded_port: u16,
) -> RemoteProcessHandle {
    let child = phase_sync::spawn_parked_child();
    let child_pid = child.id();
    RemoteProcessHandle {
        child: Arc::new(Mutex::new(child)),
        child_pid,
        forwarded_port,
        port_lease: None,
        mode: RemoteProcessMode::TunnelOnly,
        foreign_ssh_peer: Arc::new(AtomicBool::new(foreign_ssh_peer)),
        writer_process: Arc::new(()),
    }
}

fn test_remote_process_handle_with_port_lease(
    foreign_ssh_peer: bool,
    port_lease: Arc<RemoteForwardPortLease>,
) -> RemoteProcessHandle {
    let forwarded_port = port_lease.port();
    let child = phase_sync::spawn_parked_child();
    let child_pid = child.id();
    RemoteProcessHandle {
        child: Arc::new(Mutex::new(child)),
        child_pid,
        forwarded_port,
        port_lease: Some(port_lease),
        mode: RemoteProcessMode::TunnelOnly,
        foreign_ssh_peer: Arc::new(AtomicBool::new(foreign_ssh_peer)),
        writer_process: Arc::new(()),
    }
}

fn test_remote_process_handle(foreign_ssh_peer: bool) -> RemoteProcessHandle {
    test_remote_process_handle_on_port(foreign_ssh_peer, 0)
}

fn active_proxy(turn: &EOCheckedTurn, workdir: &str, foreign_ssh_peer: bool) -> ProxyWriter {
    let remote = RemoteConfig {
        id: "ssh-test".to_owned(),
        name: "Build host".to_owned(),
        transport: RemoteTransport::Ssh,
        enabled: true,
        host: Some("build.example".to_owned()),
        port: Some(22),
        user: None,
    };
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let proxy = create_test_project_session(&turn.state, Agent::Codex, &project_id, &turn.root);
    let remotes = vec![RemoteConfig::local(), remote.clone()];
    {
        let mut inner = turn.state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&proxy).expect("proxy session");
        inner.sessions[index].remote_id = Some(remote.id.clone());
        inner.sessions[index].remote_session_id = Some(PROXY_UPSTREAM_SESSION.to_owned());
        inner.sessions[index].session.workdir = workdir.to_owned();
        inner.sessions[index].engram.workdir_worktree = None;
        inner.preferences.remotes = remotes.clone();
    }
    turn.state.remote_registry.reconcile(&remotes);
    let connection = turn
        .state
        .remote_registry
        .connection(&remote)
        .unwrap()
        .connection;
    // Seed only the kernel observation. The test keeps a live child attached
    // to the current route and exercises normal resolution and overlap.
    connection.set_test_process(Some(test_remote_process_handle(foreign_ssh_peer)));
    let writer = ProxyWriter {
        session_id: proxy,
        connection,
    };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&writer.session_id).unwrap();
        note_engram_remote_writer_process(
            &mut inner.sessions[index],
            writer.connection.writer_process().as_ref(),
        );
    }
    set_status(turn, &writer.session_id, SessionStatus::Active);
    writer
}

#[test]
fn an_unproven_proxy_outside_local_worktrees_still_blocks_check_credit() {
    let (turn, worktree) = ordinary_carried_turn("overlap-unproven-proxy");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, false);
    record_overlapping_launch(&turn, &worktree);
    let line = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .expect("the holder should be told");
    assert!(
        line.contains(&proxy.session_id)
            && line.contains("a remote proxy of remote ssh-test, has an UNRESOLVED workdir"),
        "{line}"
    );
}

#[test]
fn an_unproven_relative_proxy_workdir_still_overlaps() {
    let (turn, worktree) = ordinary_carried_turn("overlap-relative-proxy");
    let proxy = active_proxy(&turn, ".", false);
    record_overlapping_launch(&turn, &worktree);
    let cause = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .expect("the holder should be told");
    assert!(
        cause.contains(&proxy.session_id) && cause.contains("UNRESOLVED"),
        "{cause}"
    );
}

#[test]
fn inconclusive_proxy_path_lookup_cannot_be_overridden_by_peer_proof() {
    let (turn, worktree) = ordinary_carried_turn("overlap-inconclusive-proxy-path");
    let malformed = format!("{}\0invalid", reported_directory(&worktree));
    let proxy = active_proxy(&turn, &malformed, true);
    record_overlapping_launch(&turn, &worktree);
    let cause = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        cause.contains(&proxy.session_id) && cause.contains("lookup was inconclusive"),
        "{cause}"
    );
}

#[test]
fn an_admitted_remote_turn_inside_a_check_uses_writer_scope() {
    for (foreign, idle_command) in [(false, false), (true, false), (false, true), (true, true)] {
        let (turn, worktree) = ordinary_carried_turn("overlap-short-remote-turn");
        let proxy = active_proxy(&turn, FOREIGN_WORKDIR, foreign);
        let remote = proxy.connection.config();
        let lease = turn.state.remote_registry.connection(&remote).unwrap();
        set_status(&turn, &proxy.session_id, SessionStatus::Idle);
        start_check_in(&turn, &worktree);
        assert_eq!(check_overlap(&turn), (false, None));

        let opening_status = if idle_command {
            SessionStatus::Idle
        } else {
            SessionStatus::Active
        };
        for (index, status) in [opening_status, SessionStatus::Idle]
            .into_iter()
            .enumerate()
        {
            let message_id = format!("remote-turn-message-{index}");
            let message = if idle_command && index == 0 {
                crate::tests::remote::remote_command_message(&message_id, "write changes", "")
            } else {
                crate::tests::remote::remote_text_message(&message_id, "Remote turn.")
            };
            turn.state
                .apply_remote_delta_event_for_request(
                    &lease,
                    DeltaEvent::MessageCreated {
                        revision: index as u64 + 1,
                        session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                        message,
                        message_id,
                        message_index: index,
                        message_count: index as u32 + 1,
                        preview: "Remote turn.".to_owned(),
                        status,
                        session_queue: None,
                        session_mutation_stamp: None,
                        session_seq: None,
                        body_seq_epoch: None,
                    },
                )
                .unwrap();
        }
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        assert_eq!(inner.sessions[index].session.status, SessionStatus::Idle);
        assert_eq!(inner.sessions[index].session.messages.len(), 2);
        drop(inner);
        let (overlapped, cause) = check_overlap(&turn);
        assert_eq!(
            overlapped, !foreign,
            "foreign={foreign}, idle_command={idle_command}"
        );
        if !foreign {
            assert!(cause.unwrap().contains(&proxy.session_id));
        }
    }
}

#[test]
fn a_buffered_writer_delta_cannot_borrow_a_replacement_ssh_peer() {
    #[derive(Clone, Copy)]
    enum ReplacementOrder {
        LiveForeignChild,
        ReplacedBeforeAuthority,
        ReplacedAfterAuthorityMark,
    }

    for order in [
        ReplacementOrder::LiveForeignChild,
        ReplacementOrder::ReplacedBeforeAuthority,
        ReplacementOrder::ReplacedAfterAuthorityMark,
    ] {
        for carried in [false, true] {
            let (turn, worktree) = ordinary_carried_turn("overlap-buffered-proxy-delta");
            let initial_foreign = matches!(order, ReplacementOrder::LiveForeignChild);
            let proxy = active_proxy(&turn, FOREIGN_WORKDIR, initial_foreign);
            let remote = proxy.connection.config();
            set_status(&turn, &proxy.session_id, SessionStatus::Idle);
            if carried {
                ordinary_launch_gate(&turn, &worktree, false);
                assert!(turn.record(|record| record.engram.carried_checks[0].fence.is_none()));
            } else {
                start_check_in(&turn, &worktree);
                assert_eq!(check_overlap(&turn), (false, None));
            }
            let writer_process = proxy.connection.writer_process().unwrap();
            let message_id = "buffered-remote-command".to_owned();
            let delta = DeltaEvent::MessageCreated {
                revision: 1,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message: crate::tests::remote::remote_command_message(&message_id, "write", ""),
                message_id,
                message_index: 0,
                message_count: 1,
                preview: String::new(),
                status: SessionStatus::Idle,
                session_queue: None,
                session_mutation_stamp: None,
                session_seq: None,
                body_seq_epoch: None,
            };
            match order {
                ReplacementOrder::LiveForeignChild => {
                    turn.state
                        .apply_remote_delta_event_for_bridge(
                            &remote,
                            &proxy.connection,
                            Some(&writer_process),
                            delta,
                        )
                        .unwrap();
                }
                ReplacementOrder::ReplacedBeforeAuthority => {
                    proxy.connection.disconnect();
                    proxy
                        .connection
                        .set_test_process(Some(test_remote_process_handle(true)));
                    let err = turn
                        .state
                        .apply_remote_delta_event_for_bridge(
                            &remote,
                            &proxy.connection,
                            Some(&writer_process),
                            delta,
                        )
                        .expect_err("frame from replaced SSH child must be rejected at authority");
                    assert!(
                        err.downcast_ref::<crate::remote::RemoteAuthorityApplyError>()
                            .is_some(),
                        "expected RemoteAuthorityApplyError, got {err:#}"
                    );
                }
                ReplacementOrder::ReplacedAfterAuthorityMark => {
                    turn.state
                        .apply_remote_delta_event_for_bridge(
                            &remote,
                            &proxy.connection,
                            Some(&writer_process),
                            delta,
                        )
                        .unwrap();
                    proxy.connection.disconnect();
                    proxy
                        .connection
                        .set_test_process(Some(test_remote_process_handle(true)));
                }
            }
            let expect_fenced = matches!(order, ReplacementOrder::ReplacedAfterAuthorityMark);
            let fenced = if carried {
                turn.record(|record| record.engram.carried_checks[0].fence.is_some())
            } else {
                check_overlap(&turn).0
            };
            assert_eq!(fenced, expect_fenced, "carried={carried}");
        }
    }
}

#[test]
fn cached_active_state_needs_metadata_from_the_live_ssh_child() {
    for refresh in [false, true] {
        let (turn, worktree) = ordinary_carried_turn("overlap-cached-ssh-writer");
        let proxy = active_proxy(&turn, FOREIGN_WORKDIR, false);
        let remote = proxy.connection.config();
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
        let apply_summary = |revision| {
            let lease = turn.state.remote_registry.connection(&remote).unwrap();
            turn.state
                .apply_remote_state_snapshot_for_request(
                    &lease,
                    StateResponse {
                        revision,
                        sessions: vec![summary.clone()],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
        };
        apply_summary(1);
        let prior_child = proxy.connection.writer_process().unwrap();
        proxy.connection.disconnect();
        proxy
            .connection
            .set_test_process(Some(test_remote_process_handle(true)));
        let message_id = "buffered-active".to_owned();
        let stale_err = turn
            .state
            .apply_remote_delta_event_for_bridge(
                &remote,
                &proxy.connection,
                Some(&prior_child),
                DeltaEvent::MessageCreated {
                    revision: 2,
                    session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                    message: crate::tests::remote::remote_text_message(&message_id, "old child"),
                    message_id,
                    message_index: 0,
                    message_count: 1,
                    preview: String::new(),
                    status: SessionStatus::Active,
                    session_queue: None,
                    session_mutation_stamp: None,
                    session_seq: None,
                    body_seq_epoch: None,
                },
            )
            .expect_err("stale child delta must be rejected after replacement");
        assert!(
            stale_err
                .downcast_ref::<crate::remote::RemoteAuthorityApplyError>()
                .is_some()
        );
        if refresh {
            apply_summary(3);
        }
        start_check_in(&turn, &worktree);
        assert_eq!(check_overlap(&turn).0, !refresh, "refresh={refresh}");
    }
}

#[test]
fn an_admitted_remote_snapshot_marks_an_open_check_when_the_proxy_enters_a_turn() {
    let (turn, worktree) = ordinary_carried_turn("overlap-short-remote-snapshot-turn");
    let proxy = active_proxy(&turn, &reported_directory(&worktree), false);
    let remote = proxy.connection.config();
    let lease = turn.state.remote_registry.connection(&remote).unwrap();
    set_status(&turn, &proxy.session_id, SessionStatus::Idle);
    start_check_in(&turn, &worktree);
    assert_eq!(check_overlap(&turn), (false, None));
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
    for (revision, status) in [(1, SessionStatus::Active), (2, SessionStatus::Idle)] {
        summary.status = status;
        turn.state
            .apply_remote_state_snapshot_for_request(
                &lease,
                StateResponse {
                    revision,
                    sessions: vec![summary.clone()],
                    orchestrators: Vec::new(),
                    projects: Vec::new(),
                    ..turn.state.snapshot()
                },
                RemoteSnapshotApplyMode::GateBySnapshotRevision,
            )
            .unwrap();
    }
    let (overlapped, cause) = check_overlap(&turn);
    assert!(overlapped);
    assert!(cause.unwrap().contains(&proxy.session_id));
}

#[test]
fn an_active_text_delta_observes_a_turn_even_when_recovery_finishes_idle() {
    use crate::tests::remote::{remote_text_message, spawn_remote_session_response_server};

    for targeted in [true, false] {
        let (turn, worktree) = ordinary_carried_turn("overlap-recovered-active-text");
        let proxy = active_proxy(&turn, &reported_directory(&worktree), false);
        let remote = proxy.connection.config();
        set_status(&turn, &proxy.session_id, SessionStatus::Idle);
        let mut repaired = {
            let mut inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy.session_id).unwrap();
            let record = &mut inner.sessions[index];
            record.session.messages.clear();
            record
                .session
                .messages
                .push(remote_text_message("body", "before"));
            record.session.messages_loaded = true;
            record.session.message_count = 1;
            record.session.session_mutation_stamp = Some(9);
            record.apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
            record.session.clone()
        };
        start_check_in(&turn, &worktree);
        assert_eq!(check_overlap(&turn), (false, None));
        let delta = DeltaEvent::MessageUpdated {
            revision: 3,
            session_id: PROXY_UPSTREAM_SESSION.to_owned(),
            message_id: "body".to_owned(),
            message_index: 0,
            message_count: 1,
            message: remote_text_message("body", "during"),
            preview: String::new(),
            status: SessionStatus::Active,
            session_mutation_stamp: Some(10),
            session_seq: Some(3),
            body_seq_epoch: Some("remote-epoch".to_owned()),
        };
        repaired.id = PROXY_UPSTREAM_SESSION.to_owned();
        repaired.remote_id = None;
        repaired.body_seq = Some(4);
        repaired.session_mutation_stamp = Some(10);
        let gap = turn
            .state
            .apply_remote_delta_event(&remote.id, delta.clone())
            .expect_err("the sequence gap must require recovery");
        assert!(
            format!("{gap:#}").contains("remote body sequence discontinuity"),
            "{gap:#}"
        );
        if targeted {
            let (port, requests, server) = spawn_remote_session_response_server(SessionResponse {
                revision: 4,
                session: repaired,
                server_instance_id: "remote-test-instance".to_owned(),
            });
            crate::tests::insert_test_remote_connection(
                &turn.state,
                &remote,
                port,
                crate::tests::TestRemoteBridgeOwnership::RequestOnly,
            );
            assert!(
                turn.state
                    .repair_remote_session_tail_after_delta_error(&remote.id, &delta)
                    .expect("newer Idle tail should be admitted with matching mutation metadata")
            );
            crate::tests::join_test_server(server);
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].starts_with("GET /api/sessions/remote-session-1?tail="));
        } else {
            turn.state
                .apply_remote_state_snapshot_with_authority(
                    &remote.id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    StateResponse {
                        revision: 4,
                        sessions: vec![crate::tests::test_state_session_summary_from_session(
                            &repaired,
                        )],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
        }
        assert_eq!(
            turn.state
                .inner
                .lock()
                .unwrap()
                .sessions
                .iter()
                .find(|record| { record.session.id == proxy.session_id })
                .unwrap()
                .session
                .status,
            SessionStatus::Idle
        );
        let (overlapped, cause) = check_overlap(&turn);
        assert!(overlapped, "targeted={targeted}");
        assert!(cause.unwrap().contains(&proxy.session_id));
    }
}

#[test]
fn an_admitted_remote_tail_fences_carried_launches_for_fresh_actions() {
    use crate::tests::remote::{remote_command_message, spawn_remote_session_response_server};

    for (repair, append, summary_first) in [
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (false, true, true),
    ] {
        let (turn, worktree) = ordinary_carried_turn("overlap-remote-tail-write");
        let proxy = active_proxy(&turn, &reported_directory(&worktree), false);
        let remote = proxy.connection.config();
        set_status(&turn, &proxy.session_id, SessionStatus::Idle);
        let mut tail = {
            let mut inner = turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&proxy.session_id).unwrap();
            let record = &mut inner.sessions[index];
            record.session.messages.clear();
            record
                .session
                .messages
                .push(remote_command_message("existing-command", "write", ""));
            record.session.messages_loaded = true;
            record.session.message_count = 1;
            record.apply_remote_body_sequence(Some(1), Some("remote-epoch".to_owned()));
            record.session.clone()
        };
        ordinary_launch_gate(&turn, &worktree, false);
        if !summary_first {
            set_status(&turn, &proxy.session_id, SessionStatus::Active);
        }
        assert_eq!(
            turn.record(|record| record.engram.carried_checks[0].fence.clone()),
            None
        );
        tail.id = PROXY_UPSTREAM_SESSION.to_owned();
        tail.remote_id = None;
        if !summary_first {
            tail.status = SessionStatus::Active;
        }
        if append {
            tail.messages
                .push(remote_command_message("later-command", "write more", ""));
            tail.message_count = 2;
        }
        tail.body_seq = Some(3);
        if summary_first {
            let lease = turn.state.remote_registry.connection(&remote).unwrap();
            let summary = crate::tests::test_state_session_summary_from_session(&tail);
            turn.state
                .apply_remote_state_snapshot_for_request(
                    &lease,
                    StateResponse {
                        revision: 2,
                        sessions: vec![summary],
                        orchestrators: Vec::new(),
                        projects: Vec::new(),
                        ..turn.state.snapshot()
                    },
                    RemoteSnapshotApplyMode::GateBySnapshotRevision,
                )
                .unwrap();
            assert!(turn.record(|record| record.engram.carried_checks[0].fence.is_some()));
        }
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
        if repair {
            // The sequence gap rejects ordinary delta apply. The retained
            // command body is unchanged, so only the recovered act fences.
            let delta = DeltaEvent::CommandUpdate {
                revision: 3,
                session_id: PROXY_UPSTREAM_SESSION.to_owned(),
                message_id: "existing-command".to_owned(),
                message_index: 0,
                message_count: 1,
                command: "write".to_owned(),
                command_language: Some("shell".to_owned()),
                output: String::new(),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Running,
                preview: String::new(),
                session_mutation_stamp: None,
                session_seq: Some(3),
                body_seq_epoch: Some("remote-epoch".to_owned()),
            };
            dispatch_remote_event(
                &turn.state,
                &remote.id,
                "delta",
                &[serde_json::to_string(&delta).unwrap()],
            )
            .unwrap();
        } else {
            turn.state
                .fetch_remote_session_tail_target(
                    &RemoteSessionTarget {
                        remote,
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
        }
        crate::tests::join_test_server(server);
        let fence = turn.record(|record| record.engram.carried_checks[0].fence.clone());
        assert_eq!(
            fence.is_some(),
            repair || append,
            "repair={repair}, append={append}, summary_first={summary_first}"
        );
        if let Some(fence) = fence {
            assert!(
                fence.contains(&proxy.session_id)
                    && fence.contains(if summary_first {
                        "transcript advanced"
                    } else {
                        "command"
                    }),
                "{fence}"
            );
        }
    }
}

#[test]
fn a_proven_foreign_proxy_does_not_overlap_a_central_check() {
    let (turn, worktree) = ordinary_carried_turn("overlap-proven-foreign-proxy");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    let stamp = || {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&proxy.session_id).unwrap();
        inner.sessions[index].mutation_stamp
    };
    let before = stamp();
    ordinary_launch_gate(&turn, &worktree, false);
    assert_eq!(stamp(), before, "writer discovery is runtime metadata");
    let root = engram_worktree_root(&worktree);
    let overlaps = || {
        let inner = turn.state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&proxy.session_id)
            .expect("proxy session");
        assert_eq!(
            engram_writer_match(&inner, index, &root).is_some(),
            engram_worktrees_may_hold(&engram_writer_worktrees(&inner, index), &root),
        );
        engram_writer_match(&inner, index, &root)
    };
    assert_eq!(overlaps(), None);
    assert_eq!(
        turn.record(|record| record.engram.carried_checks[0].fence.clone()),
        None
    );

    // A retained old reference must not keep proving a route after its
    // replacement, even while the old child is still alive.
    let local = RemoteConfig::local();
    let remotes = vec![local.clone(), proxy.connection.config()];
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let _retired = turn.state.remote_registry.publish_configs(&[local]);
        inner.preferences.remotes = remotes.clone();
        let _readded = turn.state.remote_registry.publish_configs(&remotes);
    }
    assert!(overlaps().unwrap().contains("counts in every worktree"));
}

#[test]
fn a_proxy_in_a_local_worktree_still_overlaps_that_worktree() {
    let (turn, worktree) = ordinary_carried_turn("overlap-same-host-proxy");
    let proxy = active_proxy(&turn, &reported_directory(&worktree), true);
    record_overlapping_launch(&turn, &worktree);
    let line = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        line.contains(&proxy.session_id) && line.contains("works in this worktree"),
        "{line}"
    );
    let sibling = sibling_worktree(&turn, "peer-proof-sibling");
    let sibling_root = engram_worktree_root(&sibling);
    let inner = turn.state.inner.lock().unwrap();
    let index = inner.find_session_index(&proxy.session_id).unwrap();
    assert!(engram_writer_match(&inner, index, &sibling_root).is_none());
}

#[test]
fn a_proxy_whose_proven_connection_ended_overlaps_a_finishing_check() {
    let (turn, worktree) = ordinary_carried_turn("overlap-proxy-exited-peer");
    let proxy = active_proxy(&turn, FOREIGN_WORKDIR, true);
    start_check_in(&turn, &worktree);
    assert_eq!(check_overlap(&turn), (false, None));
    {
        let process = proxy.connection.test_lock_process();
        process.as_ref().unwrap().kill_and_wait();
    }
    turn.recorder()
        .command_completed_with_exit(
            "check",
            SIZE_TEST,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    turn.wait_for_snapshots();
    let (overlapped, reason) = check_overlap(&turn);
    assert!(overlapped);
    let reason = reason.unwrap();
    assert!(
        reason.contains(&proxy.session_id) && reason.contains("counts in every worktree"),
        "{reason}"
    );
}

#[test]
fn a_launch_beside_a_writable_session_in_a_turn_there_names_that_session() {
    // The control: the same session working in this worktree overlaps the
    // launch, and the holder is told which session it was and why it matched.
    let (turn, worktree) = ordinary_carried_turn("overlap-named-writer");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    set_status(&turn, &other, SessionStatus::Active);
    read_only_child_reading_in(&turn, &worktree);
    record_overlapping_launch(&turn, &worktree);
    let line = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .expect("the holder should be told");
    let name = session_name(&turn, &other);
    assert!(
        line.contains(&other) && line.contains(&name) && line.contains("works in this worktree"),
        "{line}"
    );
}

#[test]
fn a_writer_is_told_by_the_place_it_matched() {
    // Each place a session in a turn may write in, as the holder is told it.
    let (turn, worktree) = ordinary_carried_turn("overlap-writer-places");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let elsewhere = sibling_worktree(&turn, "overlap-writer-places-sibling");
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &elsewhere);
    let root = engram_path_key(&worktree);
    let reason = |turn: &EOCheckedTurn| {
        let inner = turn.state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&other).expect("other session");
        engram_writer_match(&inner, index, &root)
    };
    let edit = |turn: &EOCheckedTurn, change: &dyn Fn(&mut SessionRecord)| {
        let mut inner = turn.state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&other).expect("other session");
        change(&mut inner.sessions[index]);
    };
    let told = |reason: Option<String>, why: &str| {
        let reason = reason.expect("the session matches");
        assert!(reason.contains(&other) && reason.contains(why), "{reason}");
    };

    // Not resolved yet: it counts in every worktree.
    told(reason(&turn), "has an UNRESOLVED worktree");
    // Resolved elsewhere, it does not match.
    turn.state.note_engram_session_worktree_off_lock(&other);
    assert_eq!(reason(&turn), None);
    // This is a selector fixture for an actual ordinary opening-root capture,
    // not a public naming request or an admission/grant.
    name_other_session_source_root(&turn, &other, &worktree);
    told(
        reason(&turn),
        "works in it as its claim's named source root",
    );
    edit(&turn, &|record| record.engram.unadmitted_active_turn = None);
    // A command it runs here, or one TermAl could not place.
    edit(&turn, &|record| {
        record.engram.running_command_worktrees =
            vec![("here".to_owned(), vec![Some(root.clone())])];
    });
    told(reason(&turn), "runs a command in it");
    edit(&turn, &|record| {
        record.engram.running_command_worktrees = vec![("lost".to_owned(), vec![None])];
    });
    told(reason(&turn), "runs a command TermAl could not place");
}

#[test]
fn a_later_writer_a_termal_write_and_a_late_name_are_each_told() {
    let (turn, worktree) = ordinary_carried_turn("overlap-later-causes");
    let cwd = fs::canonicalize(&worktree)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let cause = |turn: &EOCheckedTurn| {
        turn.record(|record| record.engram.active_turn_checks[0].overlap_cause.clone())
            .expect("the check names what overlapped it")
    };

    // Named a test only by a later start of its command.
    let mut recorder = turn.recorder();
    recorder
        .command_started_in("late", "Run the tests", None, Some(&cwd))
        .expect("the title should record");
    recorder
        .command_started_in("late", SIZE_TEST, Some(SIZE_TEST), Some(&cwd))
        .expect("the line should record");
    // The check's opening snapshot reads the worktree on its own thread; it
    // must finish before the fixture removes its directory.
    turn.wait_for_snapshots();
    assert!(
        cause(&turn).contains("named a test only by a later start"),
        "{}",
        cause(&turn)
    );

    // A write TermAl made in its worktree.
    turn.record_mut(|record| {
        let check = &mut record.engram.active_turn_checks[0];
        check.overlapped = false;
        check.overlap_cause = None;
    });
    let written = fs::canonicalize(&worktree).unwrap().join("notes.md");
    turn.state.note_engram_host_write(&written);
    assert!(cause(&turn).contains("TermAl wrote"), "{}", cause(&turn));

    // Another session that may write, in a turn where the check runs.
    turn.record_mut(|record| {
        let check = &mut record.engram.active_turn_checks[0];
        check.overlapped = false;
        check.overlap_cause = None;
    });
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    turn.state.note_engram_session_worktree_off_lock(&other);
    // Each act is told with the writer and why it matched the worktree.
    let placed = [Some(engram_path_key(&worktree))];
    for (act, did) in [
        (EngramWriterAct::Presence, "and it was in a turn"),
        (
            EngramWriterAct::Command {
                worktrees: &placed,
                ran: Some("touch notes.md"),
                unplaced: false,
            },
            "and it reported a command",
        ),
        (
            EngramWriterAct::UnreportedCommand,
            "and it ended a command whose start TermAl was not told",
        ),
        (EngramWriterAct::Edit, "and it reported an edit"),
    ] {
        turn.record_mut(|record| {
            let check = &mut record.engram.active_turn_checks[0];
            check.overlapped = false;
            check.overlap_cause = None;
        });
        {
            let mut inner = turn.state.inner.lock().expect("state mutex poisoned");
            let index = inner.find_session_index(&other).expect("other session");
            engram_mark_checks_overlapped_by(&mut inner, index, act);
        }
        let told = cause(&turn);
        assert!(
            told.contains(&other)
                && told.contains("works in this worktree")
                && told.contains(did)
                && !told.contains("touch notes.md"),
            "{told}"
        );
    }
}

#[test]
fn a_dropped_launch_line_names_what_overlapped_it_without_exposing_the_command() {
    let check = engram_check_command(GATE).expect("the actual launcher command is recognized");
    let cause = "another command of this session (key k) started";
    let line = engram_dropped_launch_line(&check, cause);
    assert!(line.contains(cause), "{line}");
    assert!(line.contains(&engram_check_fingerprint(&check)), "{line}");
    assert!(
        !line.contains(GATE),
        "the raw command is not diagnostic text: {line}"
    );
    let unnamed = engram_dropped_launch_line(&check, "another writable session");
    assert!(unnamed.contains("another writable session"), "{unnamed}");
    assert!(!unnamed.contains(cause), "{unnamed}");
}

#[test]
fn a_launch_beside_a_command_of_its_own_still_running_names_that_command() {
    // The holder's own command still running when the gate launched may
    // write under it; the refusal names that command by a digest of its
    // key. A runtime that gives no id keys a command by its whole line,
    // which can carry a secret, so the key itself is never told.
    let (turn, worktree) = ordinary_carried_turn("overlap-own-command");
    let cwd = fs::canonicalize(&worktree)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let keyed_by_line = "API_TOKEN=sentinel-secret-7731 npm run watch";
    turn.recorder()
        .command_started_in(
            keyed_by_line,
            keyed_by_line,
            Some(keyed_by_line),
            Some(&cwd),
        )
        .expect("the earlier command should record");
    record_overlapping_launch(&turn, &worktree);
    let line = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .expect("the holder should be told");
    let digest = &sha256_hex(keyed_by_line.as_bytes())[..12];
    assert!(
        line.contains(&format!(
            "another command of this session (key {digest}) was still running"
        )) && !line.contains("sentinel-secret-7731"),
        "{line}"
    );
}

#[test]
fn an_own_command_starting_under_an_open_check_is_named_by_digest_only() {
    // A command of the holder that starts while its check is open is told by
    // the digest of its key too.
    let (turn, worktree) = ordinary_carried_turn("overlap-own-command-later");
    let cwd = fs::canonicalize(&worktree)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut recorder = turn.recorder();
    recorder
        .command_started_in("check", SIZE_TEST, Some(SIZE_TEST), Some(&cwd))
        .expect("the check should record");
    // As above: the opening snapshot finishes before the fixture is removed.
    turn.wait_for_snapshots();
    let keyed_by_line = "curl -H 'Authorization: Bearer sentinel-secret-9902' x";
    recorder
        .command_started_in(
            keyed_by_line,
            keyed_by_line,
            Some(keyed_by_line),
            Some(&cwd),
        )
        .expect("the later command should record");
    let cause = turn
        .record(|record| record.engram.active_turn_checks[0].overlap_cause.clone())
        .expect("the check names what overlapped it");
    let digest = &sha256_hex(keyed_by_line.as_bytes())[..12];
    assert!(
        cause == format!("another command of this session (key {digest}) started")
            && !cause.contains("sentinel-secret-9902"),
        "{cause}"
    );
}

#[test]
fn a_launch_beside_an_own_command_running_in_another_worktree_is_carried() {
    // The opposite of the refused launches above: the holder's command runs
    // in the main checkout, where it cannot write under the gate in the named
    // root, so the gate is carried and not overlapped.
    let (turn, worktree) = ordinary_carried_turn("overlap-own-elsewhere-launch");
    turn.recorder()
        .command_started("other", "git status")
        .expect("the other command should record");
    ordinary_launch_gate(&turn, &worktree, false);
    assert_eq!(turn.record(|record| record.engram.carried_checks.len()), 1);
    assert_eq!(
        turn.record(|record| {
            let carried = &record.engram.carried_checks[0].check;
            (carried.overlapped, carried.overlap_cause.clone())
        }),
        (false, None)
    );
}

#[test]
fn a_repeated_start_that_first_places_an_own_command_in_the_checks_root_marks_it() {
    // An ACP runtime starts a call more than once (its tool call, then the
    // update that puts it in progress) and may give where it runs only in a
    // later one. Placed in the session's workdir at its first start, the
    // command marks nothing; its later start in the check's root marks the
    // check there.
    let (turn, worktree) = ordinary_carried_turn("own-command-repeated-start");
    start_check_in(&turn, &worktree);
    let mut recorder = turn.recorder();
    recorder
        .command_started_in("edit", "touch notes.txt", Some("touch notes.txt"), None)
        .expect("the first start should record");
    assert_eq!(check_overlap(&turn), (false, None));
    let here = reported_directory(&worktree);
    recorder
        .command_started_in(
            "edit",
            "touch notes.txt",
            Some("touch notes.txt"),
            Some(&here),
        )
        .expect("the repeated start should record");
    let digest = &sha256_hex("edit".as_bytes())[..12];
    assert_eq!(
        check_overlap(&turn),
        (
            true,
            Some(format!(
                "another command of this session (key {digest}) started"
            ))
        )
    );
}

#[test]
fn a_repeated_start_of_the_checks_own_command_leaves_it_unmarked() {
    // The check's own command, started again in the same place (ACP's
    // pending, then in progress), does not overlap itself.
    let (turn, worktree) = ordinary_carried_turn("own-command-own-repeat");
    start_check_in(&turn, &worktree);
    let here = reported_directory(&worktree);
    turn.recorder()
        .command_started_in("check", SIZE_TEST, Some(SIZE_TEST), Some(&here))
        .expect("the repeated start should record");
    assert_eq!(
        turn.record(|record| record.engram.active_turn_checks.len()),
        1,
        "the check still stands"
    );
    assert_eq!(check_overlap(&turn), (false, None));
}

/// The directory a runtime that reports one gives for `worktree`.
fn reported_directory(worktree: &FsPath) -> String {
    fs::canonicalize(worktree)
        .expect("the worktree canonicalizes")
        .to_string_lossy()
        .into_owned()
}

/// Starts the in-turn check `check` in `worktree`, as a runtime that reports
/// the directory does, and waits for its opening snapshot.
fn start_check_in(turn: &EOCheckedTurn, worktree: &FsPath) {
    let cwd = reported_directory(worktree);
    turn.recorder()
        .command_started_in("check", SIZE_TEST, Some(SIZE_TEST), Some(&cwd))
        .expect("the check should record");
    turn.wait_for_snapshots();
}

/// Starts the in-turn check `check` in `worktree` in the one-call form a
/// Claude session uses, its runtime reporting no directory, and waits for
/// its opening snapshot. Its `pushd` stays pending while it runs.
fn start_one_call_check_in(turn: &EOCheckedTurn, worktree: &FsPath) {
    let root = engram_source_root_display(&reported_directory(worktree));
    let line = format!("pushd \"{root}\" && {SIZE_TEST}");
    turn.recorder()
        .command_started("check", &line)
        .expect("the check should record");
    turn.wait_for_snapshots();
    assert_eq!(
        turn.record(|record| record.engram.active_turn_checks.len()),
        1,
        "the one-call form starts a check"
    );
}

/// Whether the turn's only check is overlapped, and what it names.
fn check_overlap(turn: &EOCheckedTurn) -> (bool, Option<String>) {
    turn.record(|record| {
        let check = &record.engram.active_turn_checks[0];
        (check.overlapped, check.overlap_cause.clone())
    })
}

#[test]
fn an_own_command_placed_in_another_worktree_leaves_an_open_check_unmarked() {
    // A command of the holder that runs in the main checkout, not the named
    // root the check runs in, cannot write under it: a search or a read of
    // the docs while a focused run goes on.
    let (turn, worktree) = ordinary_carried_turn("own-command-elsewhere");
    start_check_in(&turn, &worktree);
    let elsewhere = reported_directory(&turn.root);
    for (key, line) in [("search", "rg overlap src"), ("write", "touch notes.txt")] {
        turn.recorder()
            .command_started_in(key, line, Some(line), Some(&elsewhere))
            .expect("the command elsewhere should record");
    }
    assert_eq!(check_overlap(&turn), (false, None));
    // A command of the holder in the check's own root still marks it, and is
    // named as another command of the session.
    let here = reported_directory(&worktree);
    turn.recorder()
        .command_started_in(
            "write-here",
            "touch notes.txt",
            Some("touch notes.txt"),
            Some(&here),
        )
        .expect("the command here should record");
    let digest = &sha256_hex("write-here".as_bytes())[..12];
    assert_eq!(
        check_overlap(&turn),
        (
            true,
            Some(format!(
                "another command of this session (key {digest}) started"
            ))
        )
    );
}

#[test]
fn an_own_command_said_later_to_run_in_the_checks_root_marks_it() {
    // Placed elsewhere at its start, a command later said to run in the
    // check's root may write there from then on.
    let (turn, worktree) = ordinary_carried_turn("own-command-described-here");
    start_check_in(&turn, &worktree);
    let elsewhere = reported_directory(&turn.root);
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(
            "watch",
            "npm run watch",
            Some("npm run watch"),
            Some(&elsewhere),
        )
        .expect("the command should record");
    assert_eq!(check_overlap(&turn), (false, None));
    let here = reported_directory(&worktree);
    recorder
        .command_described("watch", Some("npm run watch"), Some(&here))
        .expect("the description should record");
    let digest = &sha256_hex("watch".as_bytes())[..12];
    assert_eq!(
        check_overlap(&turn),
        (
            true,
            Some(format!(
                "another command of this session (key {digest}) runs there"
            ))
        )
    );
}

#[test]
fn an_own_read_only_command_leaves_an_open_check_unmarked() {
    // A Claude session's line is read as Bash: a status, a log or a file read
    // writes nothing, wherever its shell is. While the check's `pushd` is
    // pending TermAl cannot place the session's next command, so one that
    // may write still marks the check.
    let (turn, worktree) = ordinary_carried_turn("own-command-reads");
    turn.record_mut(|record| record.session.agent = Agent::Claude);
    start_one_call_check_in(&turn, &worktree);
    let mut recorder = turn.recorder();
    for (key, line) in [
        ("status", "git status --short"),
        ("log", "git log --oneline -5"),
        ("read", "cat README.md"),
    ] {
        recorder
            .command_started(key, line)
            .expect("the read should record");
        recorder
            .command_completed_with_exit(
                key,
                line,
                "",
                CommandStatus::Success,
                EngramCommandExit::ReportedSuccess,
            )
            .expect("the read should end");
    }
    assert_eq!(check_overlap(&turn), (false, None));
    recorder
        .command_started("write", "touch notes.txt")
        .expect("the write should record");
    let digest = &sha256_hex("write".as_bytes())[..12];
    assert_eq!(
        check_overlap(&turn),
        (
            true,
            Some(format!(
                "another command of this session (key {digest}) started"
            ))
        )
    );
}

#[test]
fn a_check_started_beside_an_own_command_that_cannot_write_there_is_unmarked() {
    // Still running when the check starts, a read of the holder's, or a
    // command of its placed in another worktree, overlaps nothing.
    let (turn, worktree) = ordinary_carried_turn("own-running-elsewhere");
    let elsewhere = reported_directory(&turn.root);
    turn.recorder()
        .command_started_in(
            "watch",
            "npm run watch",
            Some("npm run watch"),
            Some(&elsewhere),
        )
        .expect("the earlier command should record");
    start_check_in(&turn, &worktree);
    assert_eq!(check_overlap(&turn), (false, None));

    let (turn, worktree) = ordinary_carried_turn("own-running-read");
    turn.record_mut(|record| record.session.agent = Agent::Claude);
    turn.recorder()
        .command_started("follow", "git log --oneline -5")
        .expect("the earlier read should record");
    start_one_call_check_in(&turn, &worktree);
    assert_eq!(check_overlap(&turn), (false, None));
}

#[test]
fn a_parallel_own_command_that_cds_into_another_worktree_leaves_a_one_call_check_unmarked() {
    // A Claude session runs two Bash calls side by side: one `cd`s into
    // another worktree and writes there, still running as the other starts a
    // one-call test in the named root. Placed where its shell was (the
    // workdir) and where its `cd` leads, the first cannot write under the
    // check.
    let (turn, worktree) = ordinary_carried_turn("own-parallel-cd-elsewhere");
    turn.record_mut(|record| record.session.agent = Agent::Claude);
    let elsewhere = sibling_worktree(&turn, "own-parallel-cd-elsewhere-sibling");
    let other = engram_source_root_display(&reported_directory(&elsewhere));
    let write = format!("cd \"{other}\" && touch out.txt");
    turn.recorder()
        .command_started("write-elsewhere", &write)
        .expect("the parallel call should record");
    start_one_call_check_in(&turn, &worktree);
    assert_eq!(check_overlap(&turn), (false, None));
}

#[test]
fn a_check_started_beside_an_own_command_never_placed_is_marked() {
    // A running command whose places were not kept (past the limit TermAl
    // keeps, say) may write anywhere: it still marks a check that starts.
    let (turn, worktree) = ordinary_carried_turn("own-running-unplaced");
    turn.record_mut(|record| {
        record
            .engram
            .running_command_keys
            .insert("unplaced".to_owned(), None);
    });
    start_check_in(&turn, &worktree);
    let digest = &sha256_hex("unplaced".as_bytes())[..12];
    assert_eq!(
        check_overlap(&turn),
        (
            true,
            Some(format!(
                "another command of this session (key {digest}) was still running"
            ))
        )
    );
}

fn attach_test_remote_tunnel(
    state: &AppState,
    remote: &RemoteConfig,
    port: u16,
    proxy_session_id: Option<&str>,
    foreign_peer: bool,
) -> (Arc<RemoteConnection>, ProxyWriter) {
    crate::tests::insert_test_remote_connection(
        state,
        remote,
        port,
        crate::tests::TestRemoteBridgeOwnership::RequestOnly,
    );
    let connection = state
        .remote_registry
        .connections
        .lock()
        .unwrap()
        .get(&remote.id)
        .cloned()
        .unwrap();
    connection.set_test_process(Some(test_remote_process_handle(foreign_peer)));
    if let Some(session_id) = proxy_session_id {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(session_id).unwrap();
        note_engram_remote_writer_process(
            &mut inner.sessions[index],
            connection.writer_process().as_ref(),
        );
    }
    let guard = ProxyWriter {
        session_id: proxy_session_id.unwrap_or_default().to_owned(),
        connection: connection.clone(),
    };
    (connection, guard)
}

#[path = "engram_remote_writer_scope.rs"]
mod remote_writer_scope;

#[path = "engram_remote_writer_transport.rs"]
mod remote_writer_transport;
