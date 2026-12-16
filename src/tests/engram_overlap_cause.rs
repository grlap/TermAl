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

#[test]
fn a_remote_proxy_in_a_turn_is_never_resolved_and_is_named_as_such() {
    // A proxy's workdir is the other host's path: TermAl does not resolve it
    // here, so the proxy keeps counting in every worktree, and the holder is
    // told it was an unresolved remote proxy.
    let (turn, worktree) = ordinary_carried_turn("overlap-remote-proxy");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let elsewhere = sibling_worktree(&turn, "overlap-remote-proxy-sibling");
    let proxy = create_test_project_session(&turn.state, Agent::Codex, &project_id, &elsewhere);
    {
        let mut inner = turn.state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&proxy).expect("proxy session");
        inner.sessions[index].remote_id = Some("ssh-test".to_owned());
    }
    set_status(&turn, &proxy, SessionStatus::Active);
    record_overlapping_launch(&turn, &worktree);
    let line = turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .expect("the holder should be told");
    assert!(
        line.contains(&proxy)
            && line.contains("a remote proxy of remote ssh-test, has an UNRESOLVED workdir"),
        "{line}"
    );
    let resolved = {
        let inner = turn.state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&proxy).expect("proxy session");
        engram_session_worktree(&inner.sessions[index])
    };
    assert_eq!(resolved, None, "the proxy's workdir is never resolved");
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
fn gemini_detached_absolute_launcher_overlaps_an_open_check_in_its_linked_worktree() {
    let straight = ('"', '"');
    for (input, prefix, segment, (open, close)) in [
        ("commit", false, "", straight),
        ("plain", false, "", straight),
        ("commit", true, "", straight),
        ("plain", true, "", straight),
        ("plain", false, "sub/", straight),
        ("plain", false, "./", straight),
        ("commit", true, "./", straight),
        ("plain", false, "", ('“', '”')),
        ("commit", false, "", ('“', '”')),
    ] {
        let (turn, worktree) =
            ordinary_carried_turn_for(&format!("gemini-detached-{input}"), Agent::Gemini);
        let relative = format!("{segment}scripts/test-launcher.mjs");
        let script = worktree.join(&relative);
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "// launcher fixture").unwrap();
        start_check_in(&turn, &worktree);
        assert_eq!(check_overlap(&turn), (false, None));

        let main = reported_directory(&turn.root);
        let pushd = if prefix {
            format!("pushd \"{}\" && ", engram_source_root_display(&main))
        } else {
            String::new()
        };
        // Keep the original spelling, even when canonicalization would erase "./".
        let root = engram_source_root_display(&reported_directory(&worktree));
        let path = format!("{root}/{relative}");
        let path = if cfg!(windows) {
            path.replace('/', "\\")
        } else {
            path
        };
        let command = format!(
            "{pushd}node {open}{path}{close} focused --detach --notify session-1 --input {input} -- cargo test"
        );
        turn.recorder()
            .command_started_in("detached", &command, Some(&command), Some(&main))
            .expect("the second command starts in main and launches its worker in the linked root");
        assert!(check_overlap(&turn).0, "{command}");
        assert_eq!(
            engram_observed_focused_launch(&command, &EngramObservationProvenance::Ambient)
                .is_some(),
            input == "commit" && segment.is_empty() && (open, close) == straight,
            "only canonical committed input gets a detached launch observation"
        );
        if open == '“' && input == "plain" {
            let mut recorder = turn.recorder();
            recorder
                .command_completed_with_exit(
                    "detached",
                    &command,
                    "STARTED",
                    CommandStatus::Success,
                    EngramCommandExit::Code(0),
                )
                .unwrap();
            recorder
                .command_completed_with_exit(
                    "check",
                    SIZE_TEST,
                    "running 1 test\ntest result: ok. 1 passed",
                    CommandStatus::Success,
                    EngramCommandExit::Code(0),
                )
                .unwrap();
            turn.wait_for_snapshots();
            let request = turn.finish();
            let checks = request["occurrence"]["observed_checks"].as_array().unwrap();
            assert_eq!(checks.len(), 1, "the plain launch adds no check");
            assert_eq!(checks[0]["observed_result"], "passed");
            assert!(checks[0].get("source_basis").is_none());
            assert_ordinary_observation_has_no_native_credit(&turn, &request);
        }
    }
}

#[test]
fn a_gemini_writer_without_a_claim_overlaps_only_the_checkout_its_launcher_can_reach() {
    let (turn, worktree) = ordinary_carried_turn("gemini-other-writer");
    let project = turn.record(|record| record.session.project_id.clone().unwrap());
    let writer = create_test_project_session(&turn.state, Agent::Gemini, &project, &turn.root);
    turn.state.note_engram_session_worktree_off_lock(&writer);
    set_status(&turn, &writer, SessionStatus::Active);
    let mut recorder = SessionRecorder::new(turn.state.clone(), writer.clone());
    let main = reported_directory(&turn.root);
    let launch = |root: &FsPath| {
        let script = root.join("scripts/test-launcher.mjs");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "// launcher fixture").unwrap();
        let path = engram_source_root_display(&reported_directory(&script));
        format!("node “{path}” focused --detach --notify session-1 --input plain -- cargo test")
    };
    let local = launch(&turn.root);
    let linked = launch(&worktree);
    start_check_in(&turn, &worktree);
    recorder
        .command_started_in("local", &local, Some(&local), Some(&main))
        .unwrap();
    assert_eq!(check_overlap(&turn), (false, None));
    recorder
        .command_started_in("linked", &linked, Some(&linked), Some(&main))
        .unwrap();
    let (overlapped, cause) = check_overlap(&turn);
    assert!(overlapped && cause.is_some_and(|why| why.contains(&writer)));
    assert!(
        engram_observed_focused_launch(&linked, &EngramObservationProvenance::Ambient).is_none()
    );
    let inner = turn.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&writer).unwrap()];
    assert!(record.engram.work_binding.is_none());
    assert!(record.engram.active_turn_checks.is_empty() && record.engram.carried_checks.is_empty());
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
