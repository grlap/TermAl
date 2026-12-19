// A Codex test still running when its turn closed: carried until Codex reports
// its end, which comes when its process exits, tagged with the turn that
// started it (src/engram/turn_checks/reported_ends.rs).
//
// Owns: the end-to-end tests of that carry. The late end arrives through the
// shared Codex app-server path (`handle_shared_codex_app_server_message`) as
// the dropped `item/completed` of a finished turn, or as one the next turn's
// routing would take. Its result stays with the original local owner and is
// never injected into a successor trace or granted native credit. A command
// that ends within its turn is observed once; only the exact item key is taken; a command of
// the holder in the worktree before the late end refuses it; a check started
// in the worktree before the late end is overlapped by it, even once its
// evidence was refused, and one started after is not; its runtime's exit
// ends it; one whose end never comes stays carried across later turns,
// told as still running, never closed by a count of turns; a host restart
// before the end closes it with outcome Unknown; a command keyed by its line,
// and a Claude or ACP session's test, are closed Unknown as before.
// Does not own: the carried checks' record, fence and credit, whose tests are
// in engram_carried_checks.rs, or closing an unended check, in
// engram_turn_checks.rs and engram_unended_closures.rs.
// New file: nothing was moved into it.
use super::*;

#[path = "engram_reported_claim_deferral.rs"]
mod claim_deferral;

#[path = "engram_reported_declared_waits.rs"]
mod declared_waits;

#[path = "engram_reported_ordinary_reuse.rs"]
mod ordinary_reuse;

/// The Codex item id the test's command runs under.
const ITEM: &str = "exec-late-item";
/// The Codex item id a second test, in the next turn, runs under.
const SECOND_ITEM: &str = "exec-second-item";
/// The thread the shared runtime knows the session by.
const THREAD: &str = "thread-late-end";
/// What a passing size test prints.
const PASSING: &str = "running 3 tests\ntest result: ok. 3 passed";

/// An ordinary Codex turn associated with claimed work and a named worktree.
fn two_turns(label: &str) -> (EOCheckedTurn, PathBuf) {
    two_turns_for(label, Agent::Codex)
}

/// An ordinary turn for `agent`, associated with claimed work and a named
/// worktree, opening and closing under that provider identity.
fn two_turns_for(label: &str, agent: Agent) -> (EOCheckedTurn, PathBuf) {
    let turn = EOCheckedTurn::start_named_for(label, agent);
    let worktree = turn.root.join(".worktrees").join("wt");
    (turn, worktree)
}

/// `worktree` as a runtime that reports a command's directory names it.
fn cwd(worktree: &FsPath) -> String {
    fs::canonicalize(worktree)
        .expect("the worktree canonicalizes")
        .to_string_lossy()
        .into_owned()
}

/// Starts the size test under the Codex item `key` in `worktree`, as Codex's
/// `item/started` does, and waits for its opening snapshot.
fn start_test(turn: &EOCheckedTurn, worktree: &FsPath, key: &str) {
    turn.recorder()
        .command_started_in(key, SIZE_TEST, Some(SIZE_TEST), Some(&cwd(worktree)))
        .expect("the start should record");
    turn.wait_for_snapshots();
}

/// The shared Codex runtime the session runs on, with the session known by
/// `THREAD`.
fn shared_runtime(turn: &EOCheckedTurn) -> SharedCodexRuntime {
    let runtime = turn.record(|record| match &record.runtime {
        SessionRuntime::Codex(handle) => handle
            .shared_session
            .as_ref()
            .expect("the session runs on the shared runtime")
            .runtime
            .clone(),
        _ => panic!("a Codex session"),
    });
    runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .entry(turn.session_id.clone())
        .or_default()
        .thread_id = Some(THREAD.to_owned());
    runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert(THREAD.to_owned(), turn.session_id.clone());
    runtime
}

/// Codex reports, on `thread`, that the command of item `key` ended `exit`
/// in the turn `gone`, which is no longer running.
fn report_late_end(turn: &EOCheckedTurn, thread: &str, key: &str, exit: i64) {
    let runtime = shared_runtime(turn);
    report_late_end_on(turn, &runtime, thread, key, SIZE_TEST, exit);
}

/// `report_late_end` through `runtime`, which may no longer be the session's,
/// for the item running `command`.
fn report_late_end_on(
    turn: &EOCheckedTurn,
    runtime: &SharedCodexRuntime,
    thread: &str,
    key: &str,
    command: &str,
    exit: i64,
) {
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "turn-gone",
                "item": {
                    "type": "commandExecution",
                    "id": key,
                    "command": command,
                    "status": if exit == 0 { "completed" } else { "failed" },
                    "exitCode": exit,
                    "aggregatedOutput": PASSING,
                },
            },
        }),
        &turn.state,
        &runtime.runtime_id,
        &Arc::new(Mutex::new(HashMap::new())),
        &runtime.sessions,
        &runtime.thread_sessions,
        &runtime.input_tx,
    )
    .expect("the late end is handled");
}

/// Waits until the closing snapshot a carried test's late end started is
/// taken.
fn wait_for_carried_snapshots(turn: &EOCheckedTurn) {
    let captures = turn.record(|record| {
        record
            .engram
            .carried_checks
            .iter()
            .filter_map(|carried| carried.check.end.as_ref().map(|end| end.end_basis.clone()))
            .collect::<Vec<_>>()
    });
    for capture in captures {
        capture.wait_until(std::time::Instant::now() + DEADLOCK_GUARD);
    }
}

fn dispatch_next_turn(turn: &EOCheckedTurn) {
    turn.begin("Continue ordinary work.");
}

/// Runs the next ordinary turn and returns its actual observation envelope.
fn next_turn_observation(turn: &EOCheckedTurn) -> Value {
    dispatch_next_turn(turn);
    turn.finish()
}

fn observed_checks(request: &Value) -> &[Value] {
    assert_eq!(request["operation"], "execution_observe", "{request:#}");
    assert_eq!(
        request["occurrence"]["kind"], "unadmitted_turn",
        "{request:#}"
    );
    assert!(
        request.get("verification_evidence").is_none(),
        "{request:#}"
    );
    request["occurrence"]["observed_checks"].as_array().unwrap()
}

fn assert_no_automatic_credit(turn: &EOCheckedTurn) {
    for request in turn.transport.requests() {
        let operation = request.request["operation"].as_str().unwrap_or_default();
        assert!(
            !matches!(
                operation,
                "session_bind"
                    | "session_status"
                    | "turn_grant_read"
                    | "turn_evaluate"
                    | "turn_begin"
                    | "turn_checkpoint"
                    | "verification_record"
                    | "verification_bind"
            ),
            "{}",
            request.request
        );
    }
}

/// The holder line pending now.
fn holder_line(turn: &EOCheckedTurn) -> String {
    turn.record(|record| record.engram.pending_source_root_line.clone())
        .unwrap_or_default()
}

/// The overlap facts the host recorded on the latest check of `turn` started
/// under the runtime key `key`: whether it was overlapped, and by what.
fn overlap_of(turn: &EOCheckedTurn, key: &str) -> (bool, Option<String>) {
    turn.record(|record| {
        let check = record
            .engram
            .active_turn_checks
            .iter()
            .rev()
            .find(|check| check.key == key)
            .unwrap_or_else(|| panic!("the check under {key} is kept after its turn"));
        (check.overlapped, check.overlap_cause.clone())
    })
}

/// The overlap cause a check records when this session's command under the
/// runtime key `running` was still running in its worktree as it started.
fn still_running_cause(running: &str) -> String {
    format!(
        "another command of this session (key {}) was still running",
        &sha256_hex(running.as_bytes())[..12]
    )
}

/// Asserts that the latest check under `key` was overlapped by this
/// session's still-running command under `running`.
fn assert_overlapped_by(turn: &EOCheckedTurn, key: &str, running: &str) {
    let (overlapped, cause) = overlap_of(turn, key);
    assert!(
        overlapped && cause.as_deref() == Some(still_running_cause(running).as_str()),
        "{key} is overlapped by {running}: {overlapped} {cause:?}"
    );
}

/// The first turn's close carries the test it left running, records nothing
/// for it, and tells the holder.
fn assert_carried_at_close(turn: &EOCheckedTurn) {
    let first = turn.finish();
    let checks = observed_checks(&first);
    assert_eq!(checks.len(), 1, "{first:#}");
    assert_eq!(checks[0]["observed_result"], "indeterminate");
    assert!(checks[0].get("finished_at").is_none());
    assert_no_automatic_credit(turn);
    turn.record(|record| {
        assert_eq!(
            record.engram.carried_checks.len(),
            1,
            "the running test is carried"
        );
        assert!(record.engram.carried_checks[0].check.end.is_none());
        assert_eq!(record.engram.carried_checks[0].check.key, ITEM);
    });
    let line = holder_line(turn);
    assert!(
        line.contains("a Codex test still running when its turn closed")
            && !line.contains("closed with outcome Unknown")
            && !line.contains("retrying"),
        "{line}"
    );
}

#[test]
fn a_legacy_carried_terminal_requires_its_exact_item_thread_and_terminal_state() {
    let (turn, worktree) = two_turns("reported-end-legacy-identity");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    let terminal = json!({
        "method": "codex/event/item_completed",
        "params": {
            "conversationId": THREAD,
            "msg": { "item": {
                "type": "CommandExecution", "id": ITEM, "command": SIZE_TEST,
                "status": "completed", "exitCode": 0, "aggregatedOutput": PASSING
            }}
        }
    });
    for (pointer, replacement) in [
        ("/params/conversationId", json!("another-thread")),
        ("/params/conversationId", Value::Null),
        ("/params/msg/item/id", json!("another-item")),
        ("/params/msg/item/id", Value::Null),
        ("/params/msg/item/command", Value::Null),
        ("/params/msg/item/type", json!("AgentMessage")),
        ("/params/msg/item/status", json!("inProgress")),
    ] {
        let mut rejected = terminal.clone();
        *rejected.pointer_mut(pointer).unwrap() = replacement;
        assert!(
            !take_shared_codex_late_command_end(
                &turn.state,
                &turn.session_id,
                Some(THREAD),
                &rejected,
                rejected.pointer("/params/msg/item").unwrap(),
            ),
            "{rejected:#}"
        );
        turn.record(|record| {
            assert!(record.engram.carried_checks[0].check.end.is_none());
            assert!(!record.engram.running_codex_tests.is_empty());
        });
    }
}

/// A Codex test that outlives its turn (its exec session polled after the
/// tool's initial yield) ends after that turn closed; Codex reports the end
/// tagged with the closed turn, which the turn's events drop. The test is
/// carried at the close and takes that end under its original owner.
#[test]
fn a_legacy_terminal_across_turns_closes_the_original_check_before_a_later_edit() {
    let (turn, worktree) = two_turns("reported-end-legacy-next-turn-edit");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    dispatch_next_turn(&turn);
    let next_generation = turn.record(|record| record.active_turn_generation);
    let runtime = shared_runtime(&turn);
    {
        let mut sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&turn.session_id).unwrap();
        shared.turn_id = Some("turn-next".to_owned());
        shared.turn_started = true;
        shared.active_turn_generation = Some(next_generation);
        shared.completed_turn_id = None;
    }
    handle_shared_codex_app_server_message(
        &json!({
            "method": "codex/event/item_completed",
            "params": {
                "conversationId": THREAD,
                "msg": {
                    "turn_id": "turn-gone",
                    "item": {
                        "type": "CommandExecution",
                        "id": ITEM,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING
                    }
                }
            }
        }),
        &turn.state,
        &runtime.runtime_id,
        &Arc::new(Mutex::new(HashMap::new())),
        &runtime.sessions,
        &runtime.thread_sessions,
        &runtime.input_tx,
    )
    .expect("the runtime terminal is handled");
    turn.record(|record| {
        assert!(
            record.engram.carried_checks[0].check.end.is_some(),
            "the exact legacy terminal must reach the original carried check"
        );
        assert!(record.engram.running_codex_tests.is_empty());
        assert!(
            engram_carried_running_key(
                &record.engram,
                record.runtime.runtime_token().as_ref(),
                &engram_path_key(&fs::canonicalize(&worktree).unwrap()),
                SECOND_ITEM,
            )
            .is_none(),
            "a later check in the worktree must see no overlap after the earlier terminal"
        );
    });
    wait_for_carried_snapshots(&turn);
    turn.record(|record| {
        assert!(!record.engram.carried_checks[0].check.open_to_writes());
        assert!(record.engram.carried_checks[0].fence.is_none());
    });

    // Also verify an uncarried running Codex test marker from an earlier turn
    // is forgotten when its explicit earlier-turn terminal arrives while the
    // successor has its production active_turn_generation.
    let uncarried_key = "exec-uncarried-running-item";
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let runtime_token = inner.sessions[index].runtime.runtime_token().unwrap();
        inner.sessions[index]
            .engram
            .running_codex_tests
            .push(EngramRunningCodexTest {
                key: uncarried_key.to_owned(),
                runtime: runtime_token,
                root_key: engram_path_key(&fs::canonicalize(&worktree).unwrap()),
                execution_id: None,
            });
    }
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-gone",
                "item": {
                    "type": "commandExecution",
                    "id": uncarried_key,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING
                }
            }
        }),
        &turn.state,
        &runtime.runtime_id,
        &Arc::new(Mutex::new(HashMap::new())),
        &runtime.sessions,
        &runtime.thread_sessions,
        &runtime.input_tx,
    )
    .expect("the uncarried earlier-turn terminal is handled");
    turn.record(|record| {
        assert!(
            record.engram.running_codex_tests.is_empty(),
            "an uncarried running Codex test must be forgotten on its earlier-turn terminal"
        );
    });

    let edited = fs::canonicalize(&worktree).unwrap().join("README.md");
    fs::write(
        &edited,
        "a source change after the terminal and closing capture\n",
    )
    .unwrap();
    // Report the new turn's own edit through its recorder. An untimed
    // watcher notification could describe an earlier write delivered late
    // and deliberately remains conservative even after a check has ended.
    turn.recorder()
        .push_diff(
            &edited.to_string_lossy(),
            "Edit after the carried command's closing capture",
            "+a source change after the terminal and closing capture",
            ChangeType::Edit,
        )
        .unwrap();
    turn.record(|record| assert!(record.engram.carried_checks[0].fence.is_none()));
    let successor = turn.finish();
    assert!(
        observed_checks(&successor).is_empty(),
        "a late terminal is not the successor's command: {successor:#}"
    );
    assert_no_automatic_credit(&turn);
}

#[test]
fn a_codex_test_that_outlives_its_turn_is_recorded_from_its_late_end() {
    let (turn, worktree) = two_turns("reported-end-credited");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    let owner = turn.record(|record| {
        let carried = &record.engram.carried_checks[0];
        (
            carried.work_id.clone(),
            carried.claim_id.clone(),
            carried.claim_fence,
            carried.check.key.clone(),
        )
    });
    report_late_end(&turn, THREAD, ITEM, 0);
    turn.record(|record| {
        let carried = &record.engram.carried_checks[0];
        assert!(carried.check.end.is_some(), "the late end is taken");
        assert_eq!(
            (
                carried.work_id.clone(),
                carried.claim_id.clone(),
                carried.claim_fence,
                carried.check.key.clone()
            ),
            owner,
            "the late end retains its exact original claim and command"
        );
    });
    wait_for_carried_snapshots(&turn);
    let successor = next_turn_observation(&turn);
    assert!(
        observed_checks(&successor).is_empty(),
        "no late fact is reassigned to the successor: {successor:#}"
    );
    assert_no_automatic_credit(&turn);
}

/// A Codex test that ends within its turn (inside the exec tool's initial
/// yield) is observed in that turn exactly once, and nothing is carried.
#[test]
fn a_codex_test_ending_within_its_turn_is_recorded_once() {
    let (turn, worktree) = two_turns("reported-end-within-turn");
    start_test(&turn, &worktree, ITEM);
    turn.recorder()
        .command_completed_with_exit(
            ITEM,
            SIZE_TEST,
            PASSING,
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .expect("the end should record");
    turn.wait_for_snapshots();
    let observation = turn.finish();
    let checks = observed_checks(&observation);
    assert_eq!(checks.len(), 1, "{observation:#}");
    assert_eq!(checks[0]["check_kind"], "test");
    assert_eq!(checks[0]["observed_result"], "passed");
    assert!(checks[0]["finished_at"].is_string());
    assert!(turn.record(|record| record.engram.carried_checks.is_empty()));
    // The same end reported again after the close is no second record.
    report_late_end(&turn, THREAD, ITEM, 0);
    let next = next_turn_observation(&turn);
    assert!(observed_checks(&next).is_empty(), "{next:#}");
    assert_no_automatic_credit(&turn);
}

/// A late end is taken only for the carried test whose Codex item it names,
/// on the session's own thread: one for another item, or on another thread,
/// is dropped as before and the carried test still waits for its own end.
#[test]
fn a_late_end_of_another_item_or_thread_is_not_taken() {
    let (turn, worktree) = two_turns("reported-end-exact-key");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);

    let still_waiting = |why: &str| {
        turn.record(|record| {
            assert_eq!(record.engram.carried_checks.len(), 1, "{why}");
            assert!(record.engram.carried_checks[0].check.end.is_none(), "{why}");
        })
    };
    report_late_end(&turn, THREAD, "exec-another-item", 0);
    still_waiting("no other end is taken as its own");
    // A thread the router also leads to this session, which is not the
    // session's own thread: its end for the same item is not this test's.
    const OTHER_THREAD: &str = "thread-of-another-session";
    shared_runtime(&turn)
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert(OTHER_THREAD.to_owned(), turn.session_id.clone());
    report_late_end(&turn, OTHER_THREAD, ITEM, 0);
    still_waiting("an end on another thread is not taken");
    let next = next_turn_observation(&turn);
    assert!(observed_checks(&next).is_empty(), "{next:#}");
    assert_no_automatic_credit(&turn);
    assert_eq!(
        turn.record(|record| record.engram.carried_checks.len()),
        1,
        "still carried, waiting for its own end"
    );
}

/// A command the holder runs in the worktree after the close and before the
/// late end may have changed what the test read: the carried test is refused
/// with that cause, never credited.
#[test]
fn a_command_in_the_worktree_before_the_late_end_refuses_the_carried_test() {
    let (turn, worktree) = two_turns("reported-end-fenced");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);

    dispatch_next_turn(&turn);
    turn.recorder()
        .command_started_in(
            "exec-writer",
            "git checkout -- README.md",
            Some("git checkout -- README.md"),
            Some(&cwd(&worktree)),
        )
        .expect("the writer starts");
    report_late_end(&turn, THREAD, ITEM, 0);
    wait_for_carried_snapshots(&turn);
    turn.record(|record| {
        let carried = &record.engram.carried_checks[0];
        assert!(
            carried
                .fence
                .as_deref()
                .is_some_and(|cause| cause.contains("this session ran a `git` command there"))
        );
    });
    let settling = turn.finish();
    assert!(observed_checks(&settling).is_empty(), "{settling:#}");
    assert_no_automatic_credit(&turn);
}

/// A host restart while a Codex test is carried closes it with outcome
/// Unknown, as a check whose end was never reported is: its end can no
/// longer reach the host.
#[test]
fn a_restart_before_the_late_end_closes_the_carried_test_unknown() {
    let (turn, worktree) = two_turns("reported-end-restart");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    let persisted = turn.record(|record| {
        serde_json::to_value(PersistedSessionRecord::from_record(record))
            .expect("the record serializes")
    });
    let loaded: PersistedSessionRecord =
        serde_json::from_value(persisted).expect("the record deserializes");
    let record = loaded.into_record().expect("the record loads");

    assert!(record.engram.carried_checks.is_empty());
    let line = record
        .engram
        .pending_source_root_line
        .expect("the holder should be told");
    assert!(
        line.contains("was not recorded: no end was reported for it before the host restarted")
            && line.contains("closed with outcome Unknown")
            && !line.contains("background full gate"),
        "{line}"
    );
}

/// The Codex runtime a test was carried under exits before its end is
/// reported: no end can come any more, so the carry is closed with outcome
/// Unknown and earns no credit, and an end reported later for that runtime's
/// item is taken by nothing.
#[test]
fn a_runtime_exit_before_the_late_end_closes_the_carried_test_unknown() {
    let (turn, worktree) = two_turns("reported-end-runtime-exit");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    let runtime = shared_runtime(&turn);
    let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));

    turn.state
        .handle_runtime_exit_if_matches(&turn.session_id, &token, Some("the runtime exited"))
        .expect("the exit is handled");
    assert!(
        turn.record(|record| record.engram.carried_checks.is_empty()),
        "the carry is closed"
    );
    let line = holder_line(&turn);
    assert!(
        line.contains("was not recorded: no end was reported for it before its runtime exited")
            && line.contains("closed with outcome Unknown")
            && line.contains(&runtime_gone_caveat("exited")),
        "{line}"
    );

    report_late_end_on(&turn, &runtime, THREAD, ITEM, SIZE_TEST, 0);
    assert!(
        turn.record(|record| record.engram.carried_checks.is_empty()),
        "the dead runtime's end is taken by nothing"
    );
    assert_no_automatic_credit(&turn);
}

/// A full gate Codex runs in the foreground, still running when its turn
/// closes, is carried until its end is reported; a workspace watcher event in
/// its worktree while it ran in its turn does not fence it once carried (source
/// agreement uses complete before/after `source_id`, never watcher veto).
#[test]
fn a_watcher_event_while_a_carried_full_gate_ran_in_its_turn_does_not_fence_it() {
    let (turn, worktree) = two_turns("reported-end-watched-gate");
    turn.recorder()
        .command_started_in(ITEM, GATE, Some(GATE), Some(&cwd(&worktree)))
        .expect("the gate starts");
    turn.wait_for_snapshots();
    let watched = normalize_user_facing_path(&fs::canonicalize(&worktree).unwrap());
    let edited = watched.join("README.md");
    let event = NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Content,
    )))
    .add_path(edited.clone());
    let scopes = [WorkspaceFileWatchScope {
        root_path: watched,
        session_id: Some(turn.session_id.clone()),
    }];
    let published = turn.state.process_workspace_watch_event(&event, &scopes);
    assert!(
        published
            .iter()
            .any(|change| change.path == edited.to_string_lossy()),
        "normal UI file-change delivery stays intact"
    );
    let fingerprint = turn.record_mut(|record| {
        record.engram.test_source_root_lines = Some(Vec::new());
        let check = record
            .engram
            .active_turn_checks
            .iter()
            .find(|check| check.key == ITEM)
            .expect("the running check owns the carry");
        engram_check_fingerprint(&check.command)
    });
    let first = turn.finish();
    assert!(first.get("verification_evidence").is_none(), "{first:#}");
    turn.record(|record| {
        assert_eq!(
            record.engram.carried_checks.len(),
            1,
            "the running test is carried"
        );
        let carried = &record.engram.carried_checks[0];
        assert_eq!(carried.check.key, ITEM);
        assert!(carried.check.end.is_none());
        assert_eq!(
            engram_check_fingerprint(&carried.check.command),
            fingerprint
        );
        assert_eq!(
            carried.fence, None,
            "a watcher event while the gate ran never installs a fence"
        );
    });
    let notices = turn.record_mut(|record| {
        record
            .engram
            .test_source_root_lines
            .take()
            .expect("this close owns its notice witness")
    });
    assert!(
        notices.iter().any(|line| {
            line.contains("a Codex test still running when its turn closed")
                && line.contains(&fingerprint)
        }),
        "the initial carry is announced: {notices:#?}"
    );
    assert!(
        notices
            .iter()
            .all(|line| !line.contains("earned no credit")),
        "the close issues no refusal for the unfenced carry: {notices:#?}"
    );
    assert!(
        turn.record(|record| record
            .engram
            .running_codex_tests
            .iter()
            .any(|running| running.key == ITEM)),
        "still running until Codex reports its end"
    );

    let runtime = shared_runtime(&turn);
    report_late_end_on(&turn, &runtime, THREAD, ITEM, GATE, 0);
    assert!(
        turn.record(|record| record.engram.running_codex_tests.is_empty()),
        "its reported end ends it"
    );
    wait_for_carried_snapshots(&turn);
    let settling = next_turn_observation(&turn);
    assert!(
        settling.get("verification_evidence").is_none(),
        "{settling:#}"
    );
    turn.record(|record| {
        assert_eq!(
            record.engram.carried_checks.len(),
            1,
            "no later turn settles it"
        );
        let carried = &record.engram.carried_checks[0];
        assert!(
            carried.check.end.is_some(),
            "its reported end is recorded on it"
        );
        assert_eq!(carried.fence, None, "its end stays unfenced");
    });
}

/// A carried Codex test whose late end was reported stays fenced until that
/// end's closing snapshot is taken (and a declared check's artifact read), as
/// a check in its turn stays open to writes: a command the holder runs in the
/// worktree while the snapshot is still being taken may be in what it records,
/// so the test is refused, never credited.
#[test]
fn a_write_while_the_late_ends_snapshot_is_taken_refuses_the_carried_test() {
    let (turn, worktree) = two_turns("reported-end-capture-window");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    report_late_end(&turn, THREAD, ITEM, 0);
    wait_for_carried_snapshots(&turn);
    // The closing snapshot, still being taken.
    let pending = Arc::new(EngramBasisCapture::default());
    turn.record_mut(|record| {
        let end = record.engram.carried_checks[0]
            .check
            .end
            .as_mut()
            .expect("the late end is recorded");
        end.end_basis = pending.clone();
    });

    dispatch_next_turn(&turn);
    turn.recorder()
        .command_started_in(
            "exec-writer",
            "git checkout -- README.md",
            Some("git checkout -- README.md"),
            Some(&cwd(&worktree)),
        )
        .expect("the writer starts");
    turn.record(|record| {
        let fence = record.engram.carried_checks[0].fence.clone();
        assert!(
            fence
                .as_deref()
                .is_some_and(|fence| fence.contains("this session ran a `git` command there")),
            "{fence:?}"
        );
    });
    pending.finish(None);
    let settling = turn.finish();
    assert!(
        settling.get("verification_evidence").is_none(),
        "{settling:#}"
    );
}

/// A carried Codex test whose late end was already reported keeps it when its
/// runtime then exits: an end that came can still be settled, so the exit
/// closes nothing, and the next checkpoint on the claim records the test.
#[test]
fn a_runtime_exit_after_the_late_end_keeps_the_reported_result() {
    let (turn, worktree) = two_turns("reported-end-exit-after-end");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    report_late_end(&turn, THREAD, ITEM, 0);
    wait_for_carried_snapshots(&turn);
    let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));

    turn.state
        .handle_runtime_exit_if_matches(&turn.session_id, &token, None)
        .expect("the exit is handled");
    turn.record(|record| {
        assert_eq!(
            record.engram.carried_checks.len(),
            1,
            "the ended test is kept"
        );
        assert!(record.engram.carried_checks[0].check.end.is_some());
    });
    assert!(
        !holder_line(&turn).contains("before its runtime exited"),
        "{}",
        holder_line(&turn)
    );
    let settling = next_turn_observation(&turn);

    assert!(
        observed_checks(&settling).is_empty(),
        "the original terminal is not a command of the new runtime: {settling:#}"
    );
    assert_no_automatic_credit(&turn);
}

/// Stop while a Codex test is still running: Stop's own close carries the
/// test, and clearing the runtime then closes it with outcome Unknown at once,
/// since the shared Codex router drops every event of a runtime that is no
/// longer the session's, so its end can never reach the host. Its carried
/// slot is freed and nothing is credited.
#[test]
fn a_stop_closes_a_carried_test_whose_end_cannot_arrive() {
    let (turn, worktree) = two_turns("reported-end-stop");
    start_test(&turn, &worktree, ITEM);

    let _ = turn.state.stop_session(&turn.session_id);
    assert!(
        turn.record(|record| record.engram.carried_checks.is_empty()),
        "the carry is closed and its slot freed"
    );
    let line = holder_line(&turn);
    assert!(
        line.contains("no end can reach the host since its runtime was stopped or replaced")
            && line.contains("closed with outcome Unknown")
            && line.contains(&runtime_gone_caveat("cleared")),
        "{line}"
    );
    assert_no_automatic_credit(&turn);
}

/// A test carried under a runtime the session no longer runs on, its runtime
/// replaced without being cleared, stays carried through the next turn and is
/// closed with outcome Unknown by the runtime clear's rule: its end can never
/// reach the host. A test carried under the session's current runtime keeps
/// waiting for its own end.
#[test]
fn a_test_carried_under_a_replaced_runtime_is_closed_at_the_next_checkpoint() {
    let (turn, worktree) = two_turns("reported-end-replaced-runtime");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    // The same test as carried by an earlier runtime of the session: the
    // fixture keeps one runtime, so the replaced one is named by its token.
    turn.record_mut(|record| {
        let mut earlier = record.engram.carried_checks[0].clone();
        earlier.check.key = "exec-earlier-item".to_owned();
        earlier.check.sequence += 100;
        earlier.runtime = Some(RuntimeToken::Codex("replaced-runtime".to_owned()));
        record.engram.carried_checks.insert(0, earlier);
    });

    let next = next_turn_observation(&turn);
    assert!(next.get("verification_evidence").is_none(), "{next:#}");
    // No turn settles a carry: both stay carried until a runtime clear.
    turn.record(|record| {
        let keys = record
            .engram
            .carried_checks
            .iter()
            .map(|carried| (carried.check.key.as_str(), carried.check.end.is_none()))
            .collect::<Vec<_>>();
        assert_eq!(keys, [("exec-earlier-item", true), (ITEM, true)]);
    });
    assert!(
        !holder_line(&turn).contains("since its runtime was stopped or replaced"),
        "{}",
        holder_line(&turn)
    );
    // The runtime clear's rule closes the replaced runtime's carry alone.
    let lines = turn.record_mut(|record| engram_take_stranded_reported_ends(record));
    turn.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        assert_eq!(record.engram.carried_checks[0].check.key, ITEM);
        assert!(record.engram.carried_checks[0].check.end.is_none());
    });
    let line = lines.join(" ");
    assert_eq!(
        line.matches("since its runtime was stopped or replaced")
            .count(),
        1,
        "{line}"
    );
    assert!(line.contains(&runtime_gone_caveat("replaced")), "{line}");
}

/// Codex can report a carried test's end, while the session's next turn
/// runs, in a frame with no turn id or tagged with that running turn, which
/// the shared path routes to the running turn: the carried test still takes
/// it as its end, by its exact item id, and is recorded at the next
/// checkpoint on the claim.
#[test]
fn a_late_end_routed_to_the_running_turn_settles_the_carried_test() {
    for (label, tagged) in [
        ("reported-end-turnless-in-next-turn", None),
        ("reported-end-tagged-next-turn", Some("turn-next")),
    ] {
        let (turn, worktree) = two_turns(label);
        start_test(&turn, &worktree, ITEM);
        assert_carried_at_close(&turn);
        dispatch_next_turn(&turn);
        let runtime = shared_runtime(&turn);
        {
            let mut sessions = runtime
                .sessions
                .lock()
                .expect("shared Codex session mutex poisoned");
            let shared = sessions
                .get_mut(&turn.session_id)
                .expect("the session is known to the shared runtime");
            shared.turn_id = Some("turn-next".to_owned());
            shared.turn_started = true;
            shared.completed_turn_id = None;
        }
        let mut params = json!({
            "threadId": THREAD,
            "item": {
                "type": "commandExecution",
                "id": ITEM,
                "command": SIZE_TEST,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": PASSING,
            },
        });
        if let Some(tagged) = tagged {
            params["turnId"] = json!(tagged);
        }
        handle_shared_codex_app_server_message(
            &json!({ "method": "item/completed", "params": params }),
            &turn.state,
            &runtime.runtime_id,
            &Arc::new(Mutex::new(HashMap::new())),
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .expect("the end is handled");
        turn.record(|record| {
            assert!(
                record.engram.carried_checks[0].check.end.is_some(),
                "{label}: the end is taken by the carried test"
            )
        });
        wait_for_carried_snapshots(&turn);
        let settling = turn.finish();
        assert!(
            observed_checks(&settling).is_empty(),
            "{label}: a routed late terminal cannot become successor evidence: {settling:#}"
        );
        assert_no_automatic_credit(&turn);
    }
}

/// Runs, in the session's next turn, a second size test in `worktree` under the
/// Codex item `SECOND_ITEM` that passes within that turn, and returns the
/// turn's ordinary observation.
fn second_test_observation(turn: &EOCheckedTurn, worktree: &FsPath) -> Value {
    passing_test_observation(turn, worktree, SECOND_ITEM)
}

/// Runs, in the session's next turn, a size test in `worktree` under the
/// Codex item `key` that passes within that turn, and returns the turn's
/// ordinary observation.
fn passing_test_observation(turn: &EOCheckedTurn, worktree: &FsPath, key: &str) -> Value {
    dispatch_next_turn(turn);
    start_test(turn, worktree, key);
    turn.recorder()
        .command_completed_with_exit(
            key,
            SIZE_TEST,
            PASSING,
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .expect("the second test's end should record");
    turn.wait_for_snapshots();
    turn.finish()
}

/// A check that starts in the worktree while a carried Codex test of the
/// session still runs there runs beside it, as beside a command still running
/// in its turn: it is overlapped, with the carried test named as still
/// running, and earns no credit, even when it ends before the carried test.
/// The overlap is recorded on the check itself.
#[test]
fn a_check_started_while_a_carried_test_still_runs_is_overlapped_by_it() {
    let (turn, worktree) = two_turns("reported-end-overlaps-next-check");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);

    let checkpoint = second_test_observation(&turn, &worktree);

    assert!(
        checkpoint.get("verification_evidence").is_none(),
        "the second test is not credited: {checkpoint:#}"
    );
    assert_overlapped_by(&turn, SECOND_ITEM, ITEM);
}

/// A carried Codex test whose end was reported runs no more: a check that
/// starts in its worktree after that is not overlapped by it. The new trace
/// reports only its own check, while the original result stays local.
#[test]
fn a_check_started_after_the_carried_tests_end_is_not_overlapped_by_it() {
    let (turn, worktree) = two_turns("reported-end-ended-before-next-check");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    report_late_end(&turn, THREAD, ITEM, 0);
    wait_for_carried_snapshots(&turn);

    let checkpoint = second_test_observation(&turn, &worktree);

    let checks = observed_checks(&checkpoint);
    assert_eq!(
        checks.len(),
        1,
        "only the successor's check: {checkpoint:#}"
    );
    assert_eq!(checks[0]["observed_result"], "passed");
    assert_no_automatic_credit(&turn);
    let line = holder_line(&turn);
    assert!(
        !line.contains("was still running") && !line.contains("earned no credit"),
        "{line}"
    );
}

/// A late direct Codex test (such as `cargo test`, not `test-launcher.mjs`)
/// whose stdout prints a `results: <dir>/results.json` line for an unrelated
/// ordinary launcher run owned by another session still settles its own
/// carried check and clears its running-test overlap marker.
#[test]
fn a_late_direct_codex_test_printing_another_runs_results_path_still_settles() {
    for (label, turn_id) in [
        ("direct-test-other-results-earlier-turn", Some("turn-gone")),
        ("direct-test-other-results-idle-turnless", None),
    ] {
        let (turn, worktree) = two_turns(label);
        let other_run_id = "test-11111111-2222-4333-8444-555555555555";
        let other_run_dir = worktree.join(".tmp").join("other-runs").join(other_run_id);
        let other_run_dir_str = other_run_dir.to_string_lossy().into_owned();
        {
            let mut inner = turn.state.inner.lock().expect("state mutex poisoned");
            inner.test_run_registrations.insert(
                other_run_id.to_owned(),
                TestRunRegistration {
                    run_id: other_run_id.to_owned(),
                    native_origin: None,
                    causal_binding: None,
                    typed_launch_admitted: false,
                    pending_plain_writer: Default::default(),
                    native_completion: None,
                    native_completion_refusal: None,
                    source_owner: None,
                    project_id: None,
                    run_directory: other_run_dir_str.clone(),
                    locator_identity: None,
                    worktree: cwd(&worktree),
                    request_identity: "other-session-request-identity".to_owned(),
                    initiating_session_id: "other-session".to_owned(),
                    owning_session_id: "other-session".to_owned(),
                    creator_pid: None,
                    registered_at: "2026-12-17T00:00:00Z".to_owned(),
                    started_at: None,
                    preset: TestRunPreset::Focused,
                    detached: Some(false),
                    stage_names: Vec::new(),
                    declared: None,
                    declared_native: None,
                    declared_terminal: None,
                    work_binding: None,
                    named_root: None,
                    authority_store: None,
                    validated_unbound: true,
                    monitoring_interrupted_at: None,
                    verification_record: None,
                    retired_check_disposition: None,
                    settlement_notice_undelivered: false,
                },
            );
        }

        start_test(&turn, &worktree, ITEM);
        assert_carried_at_close(&turn);

        let runtime = shared_runtime(&turn);
        let output = format!(
            "results: {}\n{PASSING}",
            other_run_dir.join("results.json").display()
        );
        let mut params = json!({
            "threadId": THREAD,
            "item": {
                "type": "commandExecution",
                "id": ITEM,
                "command": SIZE_TEST,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": output,
            },
        });
        if let Some(turn_id) = turn_id {
            params["turnId"] = json!(turn_id);
        }
        handle_shared_codex_app_server_message(
            &json!({ "method": "item/completed", "params": params }),
            &turn.state,
            &runtime.runtime_id,
            &Arc::new(Mutex::new(HashMap::new())),
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .expect("the late end is handled");

        turn.record(|record| {
            assert!(
                record.engram.carried_checks[0].check.end.is_some(),
                "{label}: direct test late end must settle even when output prints another run's results path"
            );
        });
        wait_for_carried_snapshots(&turn);

        let checkpoint = second_test_observation(&turn, &worktree);
        let checks = observed_checks(&checkpoint);
        assert_eq!(
            checks.len(),
            1,
            "{label}: only the successor's check: {checkpoint:#}"
        );
        assert_eq!(checks[0]["observed_result"], "passed");
        assert_no_automatic_credit(&turn);
        let line = holder_line(&turn);
        assert!(
            !line.contains("was still running") && !line.contains("earned no credit"),
            "{label}: overlap marker should be cleared after late direct test settles: {line}"
        );
    }
}

/// A wrapped declared test (such as `bash -lc 'flutter test --file-reporter ...'`)
/// carried across turns still settles its observation, declared verdict wait,
/// carried check, and overlap marker when an explicitly earlier-tagged terminal
/// arrives while a confirmed successor turn is active.
#[test]
fn a_wrapped_declared_codex_test_settles_on_earlier_turn_terminal_during_successor_turn() {
    const DECLARED: &str = "flutter test --file-reporter json:.termal-results/flutter.json";
    const WRAPPED: &str =
        "bash -lc 'flutter test --file-reporter json:.termal-results/flutter.json'";

    for (label, passed, expected_state, expected_label) in [
        ("wrapped-declared-pass", true, TestRunState::Passed, "PASS"),
        ("wrapped-declared-fail", false, TestRunState::Failed, "FAIL"),
    ] {
        let (turn, worktree) = two_turns(label);
        fs::write(worktree.join(".gitignore"), ".termal-results/\n").unwrap();
        fs::write(
            worktree.join("termal-tests.toml"),
            format!(
                "[[test]]\ncommand = '{DECLARED}'\ncwd = '.'\nartifact = '.termal-results/flutter.json'\n"
            ),
        )
        .unwrap();
        run_git_test_command(&worktree, &["add", "--", ".gitignore", "termal-tests.toml"]);
        run_git_test_command(&worktree, &["commit", "--quiet", "-m", "declare test"]);

        turn.recorder()
            .command_started_in(ITEM, WRAPPED, Some(WRAPPED), Some(&cwd(&worktree)))
            .expect("the wrapped declared start is observed");
        turn.wait_for_snapshots();
        let id = {
            let inner = turn.state.inner.lock().unwrap();
            let row = inner
                .test_run_observations
                .values()
                .find(|row| row.tool_identity == sha256_hex(ITEM.as_bytes()))
                .expect("wrapped declared observation exists");
            assert!(row.declared_artifact.is_some());
            row.execution_id.clone()
        };
        turn.finish();
        turn.record(|record| {
            let carried = record
                .engram
                .carried_checks
                .iter()
                .find(|carried| carried.check.key == ITEM)
                .expect("wrapped declared test is carried");
            assert!(carried.check.declared.is_some());
        });

        dispatch_next_turn(&turn);
        let next_gen = turn.record(|record| record.active_turn_generation);
        let runtime = shared_runtime(&turn);
        {
            let mut sessions = runtime
                .sessions
                .lock()
                .expect("shared Codex session mutex poisoned");
            let shared = sessions
                .get_mut(&turn.session_id)
                .expect("the session is known to the shared runtime");
            shared.turn_id = Some("turn-next".to_owned());
            shared.turn_started = true;
            shared.active_turn_generation = Some(next_gen);
            shared.completed_turn_id = None;
        }
        let registered = turn
            .state
            .create_test_run_wait_with(
                &turn.session_id,
                serde_json::from_value(json!({"runIds": [&id]})).unwrap(),
                &|| {},
            )
            .unwrap();
        assert!(!registered.resume_prompt_queued);

        fs::create_dir_all(worktree.join(".termal-results")).unwrap();
        fs::write(
            worktree.join(".termal-results/flutter.json"),
            if passed {
                include_bytes!("fixtures/declared-dart/flutter-pass.jsonl").as_slice()
            } else {
                include_bytes!("fixtures/declared-dart/flutter-fail.jsonl").as_slice()
            },
        )
        .unwrap();

        report_late_end_on(&turn, &runtime, THREAD, ITEM, WRAPPED, 0);
        turn.state.refresh_test_run_waits();

        {
            let inner = turn.state.inner.lock().unwrap();
            let row = &inner.test_run_observations[&id];
            assert_eq!(
                row.summary.state, expected_state,
                "{label}: wrapped declared observation must settle"
            );
            assert!(!row.declared_verdict_pending);
            assert_eq!(row.summary.exit_code, Some(0));
            let idx = inner.find_session_index(&turn.session_id).unwrap();
            let resumes: Vec<_> = inner.sessions[idx]
                .queued_prompts
                .iter()
                .filter(|prompt| prompt.pending_prompt.text.contains(&id))
                .map(|prompt| prompt.pending_prompt.text.clone())
                .collect();
            assert_eq!(resumes.len(), 1, "{label}: wait must resume once");
            assert!(
                resumes[0].contains(&format!("- Verdict: {expected_label}")),
                "{label}: {}",
                resumes[0]
            );
        }
        let reading = turn.record(|record| {
            record
                .engram
                .carried_checks
                .iter()
                .find(|carried| carried.check.key == ITEM)
                .unwrap()
                .check
                .end
                .as_ref()
                .expect("wrapped declared carried check must settle")
                .declared
                .clone()
                .unwrap()
        });
        let result = reading
            .wait_until(std::time::Instant::now() + DEADLOCK_GUARD)
            .expect("the carried check's artifact read completed");
        assert_eq!(
            match result.verdict {
                EngramTrxVerdict::Pass => "PASS",
                EngramTrxVerdict::Fail(_) => "FAIL",
                EngramTrxVerdict::Unknown(_) => "UNKNOWN",
            },
            expected_label
        );
        turn.record(|record| {
            assert!(
                record
                    .engram
                    .running_codex_tests
                    .iter()
                    .all(|running| running.key != ITEM),
                "{label}: running-test overlap marker must clear after wrapped declared terminal"
            );
        });
    }
}

/// After a settled selected FULL on a Codex item ID, carrying an ordinary
/// `cargo test --lib` across turn close and starting the same command on the
/// same item ID in the next turn must scope the earlier turnless terminal to
/// the carried execution, preserve the successor's active call and open
/// observation, and let the successor's own terminal settle its verdict and
/// finish its command card.
#[test]
fn a_carried_ordinary_codex_test_after_settled_selected_full_preserves_same_command_successor() {
    const SELECTED_FULL: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
    const ORD_CMD: &str = "cargo test --lib";
    const SUCCESSOR_OUT: &str = "running 5 tests\ntest result: ok. 5 passed";

    let (turn, worktree) = two_turns("ordinary-carry-after-settled-selected");
    let worktree_cwd = cwd(&worktree);
    let runtime = shared_runtime(&turn);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let send = |msg: &Value| {
        handle_shared_codex_app_server_message(
            msg,
            &turn.state,
            &runtime.runtime_id,
            &pending,
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .expect("Codex message handled");
    };
    let set_active_turn = |turn_id: &str| {
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&turn.session_id).unwrap();
        shared.turn_id = Some(turn_id.to_owned());
        shared.turn_started = true;
        shared.turn_started_before_response = false;
        shared.turn_id_provisional = false;
        shared.completed_turn_id = None;
        shared.active_turn_generation = Some(turn_gen);
        shared.launch_calls = Default::default();
        shared.recorder = Default::default();
        turn_gen
    };

    // Turn 1: settled selected FULL on ITEM leaves a historical selected row.
    set_active_turn("turn-1-selected");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-1-selected",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL },
        }
    }));
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-1-selected",
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": SELECTED_FULL, "status": "completed", "exitCode": 0, "aggregatedOutput": "",
            },
        }
    }));
    turn.wait_for_snapshots();
    {
        let inner = turn.state.inner.lock().unwrap();
        assert!(
            inner.test_run_observations.values().any(|row| {
                row.tool_identity == sha256_hex(ITEM.as_bytes()) && row.selected_launch
            }),
            "Turn 1 selected FULL observation must be recorded"
        );
    }
    turn.finish();

    // Turn 2: ordinary `cargo test --lib` on reused ITEM outlives its turn.
    dispatch_next_turn(&turn);
    let turn2_gen = set_active_turn("turn-2-ord-carry");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-2-ord-carry",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": ORD_CMD },
        }
    }));
    turn.wait_for_snapshots();
    let obs_turn2 = {
        let inner = turn.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .values()
            .find(|row| {
                row.tool_identity == sha256_hex(ITEM.as_bytes()) && row.turn_generation == turn2_gen
            })
            .expect("Turn 2 ordinary observation")
            .execution_id
            .clone()
    };
    turn.finish();
    turn.record(|record| {
        assert!(
            record
                .engram
                .carried_checks
                .iter()
                .any(|c| c.check.key == ITEM && c.check.end.is_none()),
            "Turn 2 ordinary test must be carried"
        );
    });

    // Turn 3: successor starts the same `cargo test --lib` on reused ITEM.
    dispatch_next_turn(&turn);
    let _turn3_gen = set_active_turn("turn-3-ord-successor");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-3-ord-successor",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": ORD_CMD },
        }
    }));
    turn.wait_for_snapshots();
    assert!(
        runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "Turn 3 successor active call must be tracked"
    );
    turn.record(|record| {
        assert!(
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|c| c.key == ITEM && c.end.is_none()),
            "Turn 3 successor check must be active before Turn 2 settles"
        );
    });

    // First turnless terminal belongs to Turn 2's carried test: it must settle
    // Turn 2 only and leave Turn 3's active call and check live.
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": ORD_CMD, "status": "completed", "exitCode": 0, "aggregatedOutput": PASSING,
            },
        }
    }));
    assert!(
        runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "carried ordinary terminal must not retire the running Turn 3 successor call"
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&obs_turn2].summary.state,
            TestRunState::Passed,
            "Turn 2 carried observation should settle Passed"
        );
    }
    turn.record(|record| {
        assert!(
            record
                .engram
                .carried_checks
                .iter()
                .any(|c| c.check.key == ITEM && c.check.end.is_some()),
            "Turn 2 carried check should settle"
        );
        assert!(
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|c| c.key == ITEM && c.end.is_none()),
            "Turn 3 successor check must remain open after Turn 2 settles"
        );
    });

    // Second turnless terminal belongs to Turn 3's successor: it must settle
    // Turn 3's check and finish its command card with Success.
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": ORD_CMD, "status": "completed", "exitCode": 0, "aggregatedOutput": SUCCESSOR_OUT,
            },
        }
    }));
    assert!(
        !runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "Turn 3 successor call should retire on its own terminal"
    );
    turn.record(|record| {
        assert!(
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|c| c.key == ITEM && c.end.is_some()),
            "Turn 3 successor check must settle on its own terminal"
        );
    });
    {
        let inner = turn.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn.session_id).unwrap();
        assert!(
            inner.sessions[idx].session.messages.iter().any(|m| {
                matches!(
                    m,
                    Message::Command { command, output, status, .. }
                        if command == ORD_CMD && output == SUCCESSOR_OUT && *status == CommandStatus::Success
                )
            }),
            "Turn 3 successor command card must finish with Success"
        );
    }
}

/// When a completed ordinary `cargo test --lib` (A) competes with a live
/// carried `cargo test --lib` (B) and an active successor (C) on a reused
/// Codex item ID that also holds a settled selected FULL, an outputless
/// turnless duplicate of A must remain Ambiguous (no-op): B stays live with
/// its overlap marker intact and C stays active and unmodified.
#[test]
fn an_ambiguous_ordinary_duplicate_after_settled_selected_full_preserves_carry_and_successor() {
    const SELECTED_FULL: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
    const ORD_CMD: &str = "cargo test --lib";
    const A_DUP_OUT: &str = "running 3 tests\ntest result: FAILED. 0 passed; 3 failed";

    let (turn, worktree) = two_turns("ambiguous-ordinary-dup-after-selected");
    let worktree_cwd = cwd(&worktree);
    let runtime = shared_runtime(&turn);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let send = |msg: &Value| {
        handle_shared_codex_app_server_message(
            msg,
            &turn.state,
            &runtime.runtime_id,
            &pending,
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .expect("Codex message handled");
    };
    let set_active_turn = |turn_id: &str| {
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&turn.session_id).unwrap();
        shared.turn_id = Some(turn_id.to_owned());
        shared.turn_started = true;
        shared.turn_started_before_response = false;
        shared.turn_id_provisional = false;
        shared.completed_turn_id = None;
        shared.active_turn_generation = Some(turn_gen);
        shared.launch_calls = Default::default();
        shared.recorder = Default::default();
        turn_gen
    };

    // Turn 1: settled selected FULL on ITEM.
    set_active_turn("turn-1-selected");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-1-selected",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL },
        }
    }));
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-1-selected",
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": SELECTED_FULL, "status": "completed", "exitCode": 0, "aggregatedOutput": "",
            },
        }
    }));
    turn.wait_for_snapshots();
    turn.finish();

    // Turn 2 (A): finished ordinary `cargo test --lib` on reused ITEM.
    dispatch_next_turn(&turn);
    let turn2_gen = set_active_turn("turn-2-ord-a");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-2-ord-a",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": ORD_CMD },
        }
    }));
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-2-ord-a",
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": ORD_CMD, "status": "completed", "exitCode": 0, "aggregatedOutput": PASSING,
            },
        }
    }));
    turn.wait_for_snapshots();
    {
        let inner = turn.state.inner.lock().unwrap();
        assert!(
            inner.test_run_observations.values().any(|row| {
                row.tool_identity == sha256_hex(ITEM.as_bytes())
                    && row.turn_generation == turn2_gen
                    && row.summary.state == TestRunState::Passed
            }),
            "Turn 2 ordinary A must be settled Passed"
        );
    }
    turn.finish();

    // Turn 3 (B): carried ordinary `cargo test --lib` on reused ITEM.
    dispatch_next_turn(&turn);
    let turn3_gen = set_active_turn("turn-3-ord-b-carry");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-3-ord-b-carry",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": ORD_CMD },
        }
    }));
    turn.wait_for_snapshots();
    let obs_b = {
        let inner = turn.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .values()
            .find(|row| {
                row.tool_identity == sha256_hex(ITEM.as_bytes()) && row.turn_generation == turn3_gen
            })
            .expect("Turn 3 ordinary B observation")
            .execution_id
            .clone()
    };
    turn.finish();
    turn.record(|record| {
        assert!(
            record
                .engram
                .carried_checks
                .iter()
                .any(|c| c.check.key == ITEM && c.check.end.is_none()),
            "Turn 3 ordinary B must be carried"
        );
        assert!(
            record
                .engram
                .running_codex_tests
                .iter()
                .any(|r| r.key == ITEM),
            "Turn 3 carried B must retain its running_codex_tests overlap marker"
        );
    });

    // Turn 4 (C): successor starts the same `cargo test --lib` on reused ITEM.
    dispatch_next_turn(&turn);
    let _turn4_gen = set_active_turn("turn-4-ord-c");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-4-ord-c",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": ORD_CMD },
        }
    }));
    turn.wait_for_snapshots();
    assert!(
        runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "Turn 4 successor C active call must be tracked"
    );

    // Delayed turnless duplicate of A without locator must be ignored as
    // Ambiguous: B stays Running/open with its overlap marker, and C stays
    // live with no verdict or output overwritten.
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": ORD_CMD, "status": "failed", "exitCode": 1, "aggregatedOutput": A_DUP_OUT,
            },
        }
    }));
    {
        let inner = turn.state.inner.lock().unwrap();
        let row_b = &inner.test_run_observations[&obs_b];
        assert_eq!(
            row_b.summary.state,
            TestRunState::Running,
            "ambiguous duplicate of A must leave carried B Running"
        );
        assert!(row_b.summary.ended_at.is_none());
        let idx = inner.find_session_index(&turn.session_id).unwrap();
        assert!(
            !inner.sessions[idx]
                .session
                .messages
                .iter()
                .any(|m| { matches!(m, Message::Command { output, .. } if output == A_DUP_OUT) }),
            "ambiguous duplicate of A must not overwrite C's command card"
        );
    }
    turn.record(|record| {
        assert!(
            record
                .engram
                .carried_checks
                .iter()
                .any(|c| c.check.key == ITEM && c.check.end.is_none()),
            "ambiguous duplicate of A must leave B's carried check open"
        );
        assert!(
            record
                .engram
                .running_codex_tests
                .iter()
                .any(|r| r.key == ITEM),
            "ambiguous duplicate of A must preserve B's running_codex_tests overlap marker"
        );
        assert!(
            !record.engram.has_consumed_codex_terminal(&obs_b),
            "ambiguous duplicate of A must not mark B's terminal consumed"
        );
        assert!(
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|c| c.key == ITEM && c.end.is_none()),
            "ambiguous duplicate of A must leave C's active check open"
        );
    });
    assert!(
        runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "ambiguous duplicate of A must leave Turn 4 successor C active"
    );
}

/// Companion to the ambiguous ordinary duplicate regression: when A (finished),
/// B (carried), and C (active) share a reused Codex item ID with a settled
/// selected FULL using an ordinary non-selected `focused` launcher, a delayed
/// no-locator duplicate of A leaves B and C intact, and the subsequent
/// locator-bearing terminals for B and C each settle their exact owner once.
#[test]
fn a_locator_terminal_settles_carry_and_successor_after_ambiguous_ordinary_duplicate() {
    const SELECTED_FULL: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
    const A_DUP_OUT: &str = "running 3 tests\ntest result: FAILED. 0 passed; 3 failed";
    const SUCCESSOR_OUT: &str = "running 5 tests\ntest result: ok. 5 passed";

    let (turn, worktree) = two_turns("ambiguous-dup-then-locator-settlement");
    let worktree_cwd = cwd(&worktree);
    let runs_root = EngramHost::run_artifact_directory(&worktree)
        .expect("worktree exposes launcher run artifact directory");
    let run_id_a = "test-11111111-2222-4333-8444-aaaaaaaaaaaa";
    let run_id_b = "test-11111111-2222-4333-8444-bbbbbbbbbbbb";
    let dir_a = runs_root.join(run_id_a);
    let dir_b = runs_root.join(run_id_b);
    let write_focused_run = |dir: &FsPath, run_id: &str| -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("request.json"),
            serde_json::to_vec(&json!({
                "runId": run_id,
                "root": worktree_cwd,
                "owner": turn.session_id,
                "full": false,
                "detached": false,
                "input": "worktree",
                "started": test_run_timestamp(),
                "creatorPid": std::process::id(),
                "stages": [{"name": "focused", "command": "cargo", "args": ["test", "--lib"]}],
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("results.json"),
            serde_json::to_vec(&json!({
                "runId": run_id,
                "state": "running",
                "stages": [{"name": "focused", "state": "unrun"}],
            }))
            .unwrap(),
        )
        .unwrap();
        fs::canonicalize(dir).unwrap()
    };

    let runtime = shared_runtime(&turn);
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let send = |msg: &Value| {
        handle_shared_codex_app_server_message(
            msg,
            &turn.state,
            &runtime.runtime_id,
            &pending,
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .expect("Codex message handled");
    };
    let set_active_turn = |turn_id: &str| {
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&turn.session_id).unwrap();
        shared.turn_id = Some(turn_id.to_owned());
        shared.turn_started = true;
        shared.turn_started_before_response = false;
        shared.turn_id_provisional = false;
        shared.completed_turn_id = None;
        shared.active_turn_generation = Some(turn_gen);
        shared.launch_calls = Default::default();
        shared.recorder = Default::default();
        turn_gen
    };

    // Turn 1: settled selected FULL on ITEM.
    set_active_turn("turn-1-selected");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-1-selected",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL },
        }
    }));
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-1-selected",
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": SELECTED_FULL, "status": "completed", "exitCode": 0, "aggregatedOutput": "",
            },
        }
    }));
    turn.wait_for_snapshots();
    turn.finish();

    // Turn 2 (A): finished ordinary `focused` launcher on ITEM.
    dispatch_next_turn(&turn);
    set_active_turn("turn-2-foc-a");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-2-foc-a",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
        }
    }));
    let dir_a = write_focused_run(&dir_a, run_id_a);
    let run_a = format!("RUN {}\n{PASSING}", dir_a.display());
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-2-foc-a",
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": FOCUSED_CMD, "status": "completed", "exitCode": 0, "aggregatedOutput": run_a,
            },
        }
    }));
    turn.wait_for_snapshots();
    turn.finish();

    // Turn 3 (B): carried ordinary `focused` launcher bound to dir_b via outputDelta.
    dispatch_next_turn(&turn);
    let turn3_gen = set_active_turn("turn-3-foc-b");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-3-foc-b",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
        }
    }));
    let dir_b = write_focused_run(&dir_b, run_id_b);
    let run_b_delta = format!("RUN {}\n", dir_b.display());
    let run_b_done = format!("RUN {}\n{PASSING}", dir_b.display());
    turn.state.observe_test_command_artifact(
        &turn.session_id,
        &EngramObservationProvenance::Runtime {
            token: RuntimeToken::Codex(runtime.runtime_id.clone()),
            turn_generation: turn3_gen,
        },
        ITEM,
        FOCUSED_CMD,
        &run_b_delta,
        false,
    );
    turn.wait_for_snapshots();
    let obs_b = {
        let inner = turn.state.inner.lock().unwrap();
        let row = inner
            .test_run_observations
            .values()
            .find(|row| {
                row.tool_identity == sha256_hex(ITEM.as_bytes()) && row.turn_generation == turn3_gen
            })
            .expect("Turn 3 focused B observation");
        assert!(
            row.artifact.is_some(),
            "Turn 3 focused B must bind dir_b via outputDelta (refusal={:?})",
            row.native_completion_refusal
        );
        row.execution_id.clone()
    };
    turn.finish();

    // Turn 4 (C): active ordinary `focused` launcher on reused ITEM.
    dispatch_next_turn(&turn);
    let _turn4_gen = set_active_turn("turn-4-foc-c");
    send(&json!({
        "method": "item/started",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-4-foc-c",
            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
        }
    }));
    turn.wait_for_snapshots();
    assert!(
        runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "Turn 4 successor C active call must be tracked"
    );

    // Outputless turnless duplicate of A must be dropped as Ambiguous: B stays
    // Running with its overlap marker and C stays active with no output lost.
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": FOCUSED_CMD, "status": "failed", "exitCode": 1, "aggregatedOutput": A_DUP_OUT,
            },
        }
    }));
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&obs_b].summary.state,
            TestRunState::Running
        );
    }
    turn.record(|record| {
        assert!(
            record
                .engram
                .running_codex_tests
                .iter()
                .any(|r| r.key == ITEM)
        );
        assert!(!record.engram.has_consumed_codex_terminal(&obs_b));
        assert!(
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|c| c.key == ITEM && c.end.is_none()),
            "Turn 4 successor C check must remain open after ambiguous duplicate"
        );
    });
    assert!(
        runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "ambiguous duplicate must leave Turn 4 successor C active"
    );

    // Proper locator-bearing terminal for B settles B once and leaves C active.
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": FOCUSED_CMD, "status": "completed", "exitCode": 0, "aggregatedOutput": run_b_done,
            },
        }
    }));
    let b_ended_at = {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&obs_b].summary.state,
            TestRunState::Passed
        );
        inner.test_run_observations[&obs_b].summary.ended_at.clone()
    };
    assert!(b_ended_at.is_some());
    assert!(
        runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "Turn 3 B locator settlement must leave Turn 4 successor C active"
    );
    // Repeating B's terminal with a conflicting exit must be ignored (settled once).
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": FOCUSED_CMD, "status": "failed", "exitCode": 1,
                "aggregatedOutput": format!("RUN {}\n{A_DUP_OUT}", dir_b.display()),
            },
        }
    }));
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&obs_b].summary.state,
            TestRunState::Passed
        );
        assert_eq!(
            inner.test_run_observations[&obs_b].summary.ended_at,
            b_ended_at
        );
    }

    // Proper terminal for C settles C once and finishes its command card.
    send(&json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "item": {
                "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd,
                "command": FOCUSED_CMD, "status": "completed", "exitCode": 0, "aggregatedOutput": SUCCESSOR_OUT,
            },
        }
    }));
    assert!(
        !runtime.sessions.lock().unwrap()[&turn.session_id]
            .launch_calls
            .has_active_call(ITEM),
        "Turn 4 successor C call should retire on its own terminal"
    );
    turn.record(|record| {
        assert!(
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|c| c.key == ITEM && c.end.is_some()),
            "Turn 4 successor C check must settle on its own terminal"
        );
    });
    {
        let inner = turn.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn.session_id).unwrap();
        assert!(
            inner.sessions[idx].session.messages.iter().any(|m| {
                matches!(
                    m,
                    Message::Command { command, output, status, .. }
                        if command == FOCUSED_CMD && output == SUCCESSOR_OUT && *status == CommandStatus::Success
                )
            }),
            "Turn 4 successor C command card must finish with Success and preserve output"
        );
    }
}

/// A second claimed session in the same AppState, with its own runtime and
/// control replies. Its checks run in the original session's named worktree.
fn another_checking_session(owner: &EOCheckedTurn, worktree: &FsPath) -> EOCheckedTurn {
    let project = owner.record(|record| record.session.project_id.clone().unwrap());
    let session_id = create_test_project_session(&owner.state, Agent::Codex, &project, worktree);
    {
        let mut inner = owner.state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].engram.context_nudge_pending = false;
    }
    let binding = test_control_work_binding("other-running-test", 1);
    let transport = ScriptedEngramControlTransport::new([]);
    transport.set_current_work_binding(Some(binding.clone()));
    transport.enable_named_roots(&session_id, &binding);
    // The ordinary work service answers for S2, as the main fixture's does
    // for its session, so naming can associate S2 with its held claim.
    transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .work_session_read_reply = Some(Ok(json!({
        "project_id": "github.com/example/source-root", "session_id": session_id,
        "work_session": true, "capabilities": ["host_work_v1"],
    })));
    transport.replace_held_claims([Ok(claim_deferral::held_snapshot(&[&binding], &binding))]);
    owner
        .state
        .install_control_test_transport(transport.clone());
    let mut other = EOCheckedTurn::from_session(
        owner.state.clone(),
        session_id,
        owner.root.clone(),
        transport,
        owner._runtime_rx.clone(),
        owner.sources.clone(),
    );
    other.host = owner.host.clone();
    // Naming the shared worktree is what associates S2 with its claim.
    other
        .state
        .name_engram_source_root(
            &other.session_id,
            EngramSourceRootRequest {
                work: binding.work_id.clone(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("ordinary work services name S2's root without admitting a turn");
    assert_eq!(
        other.record(|record| record.engram.work_binding.clone()),
        Some(binding),
        "naming established S2's claim association"
    );
    dispatch_next_turn(&other);
    other.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Active);
        assert!(
            record.engram.unadmitted_active_turn.is_some(),
            "S2 owns its distinct ordinary trace"
        );
    });
    assert_no_automatic_credit(&other);
    other
}

/// Session S1 is Idle, but its Codex process still writes in W. Session S2's
/// check in W cannot earn credit until S1 reports that process's end. Codex
/// item keys are session-scoped, so deliberately reuse the same key in S2.
#[test]
fn another_sessions_carried_codex_test_overlaps_until_its_reported_end() {
    let (owner, worktree) = two_turns("reported-end-other-session");
    start_test(&owner, &worktree, ITEM);
    assert_carried_at_close(&owner);
    assert_eq!(
        owner.record(|record| record.session.status),
        SessionStatus::Idle
    );
    let other = another_checking_session(&owner, &worktree);

    start_test(&other, &worktree, ITEM);
    other
        .recorder()
        .command_completed_with_exit(
            ITEM,
            SIZE_TEST,
            PASSING,
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .expect("S2's passing check ends");
    other.wait_for_snapshots();
    let checkpoint = other.finish();
    assert!(
        checkpoint.get("verification_evidence").is_none(),
        "S1's still-running test prevents S2's credit: {checkpoint:#}"
    );
    let (overlapped, cause) = overlap_of(&other, ITEM);
    let cause = cause.unwrap_or_default();
    assert!(
        overlapped
            && cause.contains(&owner.session_id)
            && cause.contains("another session's still-running test")
            && cause.contains(&sha256_hex(ITEM.as_bytes())[..12]),
        "the original owner and test are identified on S2's check: {cause}"
    );
    assert!(owner.record(|record| !record.engram.running_codex_tests.is_empty()));

    report_late_end(&owner, THREAD, ITEM, 0);
    assert!(owner.record(|record| record.engram.running_codex_tests.is_empty()));
    let checkpoint = passing_test_observation(&other, &worktree, ITEM);
    let checks = observed_checks(&checkpoint);
    assert_eq!(checks.len(), 1, "only S2's own check: {checkpoint:#}");
    assert_eq!(checks[0]["observed_result"], "passed");
    assert_no_automatic_credit(&other);
}

/// The cross-session hazard is scoped to its owner's current runtime, its
/// captured worktree, and a writable owner. Refusing the carried evidence
/// alone must not erase the hazard; runtime exit does end its lifetime.
#[test]
fn another_sessions_carried_codex_test_respects_owner_scope() {
    let (owner, worktree) = two_turns("reported-end-other-scope");
    start_test(&owner, &worktree, ITEM);
    assert_carried_at_close(&owner);
    let project = owner.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&owner.state, Agent::Codex, &project, &worktree);
    let running = owner.record(|record| record.engram.running_codex_tests[0].clone());
    let cause = || {
        let inner = owner.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        engram_other_writer_cause(&inner, index, &running.root_key)
    };
    assert!(cause().is_some(), "the idle owner's live test overlaps S2");
    {
        let inner = owner.state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner.session_id).unwrap();
        assert!(
            engram_other_writer_cause(&inner, index, &running.root_key).is_none(),
            "the other-writer lookup does not include its own session"
        );
    }

    owner.record_mut(|record| {
        record.engram.running_codex_tests[0].runtime =
            RuntimeToken::Codex("replaced-owner-runtime".to_owned());
    });
    assert!(
        cause().is_none(),
        "a replaced runtime's stale record is ignored"
    );
    owner.record_mut(|record| record.engram.running_codex_tests[0] = running.clone());
    let elsewhere = sibling_worktree(&owner, "other-running-root");
    owner.record_mut(|record| {
        record.engram.running_codex_tests[0].root_key = engram_worktree_root(&elsewhere);
    });
    assert!(
        cause().is_none(),
        "a different worktree does not overlap S2"
    );
    owner.record_mut(|record| {
        record.engram.running_codex_tests[0] = running.clone();
        record.engram.carried_checks.clear();
    });
    assert!(
        cause().is_some(),
        "discarded evidence does not end its process"
    );

    let (delegation, _) = super::super::install_required_review_delegation(&owner.state, &other);
    {
        let mut inner = owner.state.inner.lock().unwrap();
        let review = inner
            .delegations
            .iter_mut()
            .find(|entry| entry.id == delegation)
            .unwrap();
        review.child_session_id = owner.session_id.clone();
        let index = inner.find_session_index(&owner.session_id).unwrap();
        inner.sessions[index].session.parent_delegation_id = Some(delegation.clone());
    }
    assert!(cause().is_none(), "a read-only owner cannot overlap S2");
    {
        let mut inner = owner.state.inner.lock().unwrap();
        inner.delegations.retain(|entry| entry.id != delegation);
        let index = inner.find_session_index(&owner.session_id).unwrap();
        inner.sessions[index].session.parent_delegation_id = None;
    }
    assert!(
        cause().is_some(),
        "the live writable owner is still counted"
    );
    owner
        .state
        .handle_runtime_exit_if_matches(&owner.session_id, &running.runtime, Some("runtime exited"))
        .expect("the owner's runtime exit is handled");
    assert!(
        cause().is_none(),
        "runtime exit ends the cross-session hazard"
    );
}

/// Fencing a carried Codex test does not end its process: a check B started
/// in its worktree fences it, and it stays carried, yet a check C a turn
/// later is still overlapped with it named as still running. Once its end is
/// reported, a check D started after it is not overlapped by it and is
/// observed as passed.
#[test]
fn a_refused_carried_test_still_overlaps_later_checks_until_its_end() {
    let (turn, worktree) = two_turns("reported-end-refused-still-running");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    let checkpoint = passing_test_observation(&turn, &worktree, "exec-b");
    assert!(
        checkpoint.get("verification_evidence").is_none(),
        "{checkpoint:#}"
    );
    assert_overlapped_by(&turn, "exec-b", ITEM);
    // B's command fenced the carry; no turn settles or refuses it, and its
    // process still counts as running.
    turn.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1, "still carried");
        let carried = &record.engram.carried_checks[0];
        assert_eq!(carried.check.key, ITEM);
        assert!(carried.check.end.is_none());
        assert!(
            carried
                .fence
                .as_deref()
                .is_some_and(|cause| cause.contains("this session ran a `cargo` command there")),
            "B's command fenced it: {:?}",
            carried.fence
        );
        assert!(
            record
                .engram
                .running_codex_tests
                .iter()
                .any(|running| running.key == ITEM)
        );
    });
    let refused = holder_line(&turn);
    assert!(
        !refused.contains("earned no credit") && !refused.contains(STILL_RUNNING_AFTER_REFUSAL),
        "no refusal is issued for the fenced carry: {refused}"
    );

    let checkpoint = passing_test_observation(&turn, &worktree, "exec-c");
    assert!(
        checkpoint.get("verification_evidence").is_none(),
        "C runs beside it and earns no credit: {checkpoint:#}"
    );
    assert_overlapped_by(&turn, "exec-c", ITEM);

    report_late_end(&turn, THREAD, ITEM, 0);
    assert!(
        turn.record(|record| record.engram.running_codex_tests.is_empty()),
        "its reported end ends it, carried or not"
    );
    let checkpoint = passing_test_observation(&turn, &worktree, "exec-d");
    let checks = observed_checks(&checkpoint);
    assert_eq!(checks.len(), 1, "only D's own check: {checkpoint:#}");
    assert_eq!(checks[0]["observed_result"], "passed");
    assert_no_automatic_credit(&turn);
}

/// What a line closing a carried Codex test still waiting for its end says
/// when its runtime was `gone` (cleared, replaced or exited): the host
/// stopped counting it as running, which does not prove its command ended.
fn runtime_gone_caveat(gone: &str) -> String {
    format!(
        "its runtime was {gone}: this does not prove the command ended; a later check in \
         this worktree may read what it still writes"
    )
}

/// What a refused Codex test's line says while its end has not come.
const STILL_RUNNING_AFTER_REFUSAL: &str = "It is still running, and later checks in its \
     worktree are overlapped until it ends; ending its process, or Stopping the session \
     (whose runtime exit closes it), ends the wait.";

/// Six hours after its launch a carried Codex test is past its age bound,
/// but its process may still run: it stays carried, and a check started in
/// its worktree after that is still overlapped with it named.
#[test]
fn an_expired_carried_test_still_overlaps_later_checks() {
    let (turn, worktree) = two_turns("reported-end-expired-still-running");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    turn.record_mut(|record| {
        record.engram.carried_checks[0].check.started_at =
            (chrono::Utc::now() - chrono::Duration::hours(7)).to_rfc3339();
    });
    turn.state.poll_engram_carried_runs();
    turn.record(|record| {
        assert!(engram_has_open_check(record));
        assert_eq!(record.engram.carried_checks.len(), 1);
    });

    let expiring = next_turn_observation(&turn);
    assert!(
        expiring.get("verification_evidence").is_none(),
        "{expiring:#}"
    );
    // Past its age bound it is still carried: only its reported end or its
    // runtime's going removes it, and its process still counts as running.
    turn.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1, "still carried");
        let carried = &record.engram.carried_checks[0];
        assert_eq!(carried.check.key, ITEM);
        assert!(carried.check.end.is_none());
        assert!(
            engram_carried_check_expired(carried, chrono::Utc::now()),
            "its launch is past the carried-check age bound"
        );
        assert!(
            record
                .engram
                .running_codex_tests
                .iter()
                .any(|running| running.key == ITEM)
        );
    });
    let expired = holder_line(&turn);
    assert!(
        !expired.contains("within six hours of its launch")
            && !expired.contains(STILL_RUNNING_AFTER_REFUSAL),
        "no expiry refusal is issued: {expired}"
    );

    let checkpoint = passing_test_observation(&turn, &worktree, "exec-after-expiry");
    assert!(
        checkpoint.get("verification_evidence").is_none(),
        "{checkpoint:#}"
    );
    assert_overlapped_by(&turn, "exec-after-expiry", ITEM);
}

/// A carried Codex test whose end never comes, its runtime alive, is never
/// closed by a count of turns: Codex reports no other fact that its process
/// is gone, and it may still write what later checks read. It stays carried
/// across later turns, its holder is told it is still running, what that
/// holds up and how to end the wait, and a check started in its worktree
/// turns later is overlapped with it named as still running.
#[test]
fn a_carried_test_whose_end_never_comes_stays_carried_across_later_turns() {
    let (turn, worktree) = two_turns("reported-end-never-comes");
    start_test(&turn, &worktree, ITEM);
    let carried = holder_line_after_carry(&turn);
    assert!(
        carried.contains("remains owned by its original turn until its end is reported")
            && carried.contains("Later checks in its worktree remain overlapped while it runs")
            && carried
                .contains("stopping the session closes this observation with an unknown outcome"),
        "{carried}"
    );

    let still_carried = |why: &str| {
        turn.record(|record| {
            assert_eq!(record.engram.carried_checks.len(), 1, "{why}");
            assert_eq!(record.engram.carried_checks[0].check.key, ITEM, "{why}");
            assert!(record.engram.carried_checks[0].check.end.is_none(), "{why}");
        })
    };
    for later in 1..=2 {
        let checkpoint = next_turn_observation(&turn);
        assert!(
            checkpoint.get("verification_evidence").is_none(),
            "turn {later}: {checkpoint:#}"
        );
        still_carried(&format!("still carried after later turn {later}"));
    }

    let checkpoint = second_test_observation(&turn, &worktree);
    assert!(
        checkpoint.get("verification_evidence").is_none(),
        "a check beside it earns no credit: {checkpoint:#}"
    );
    assert_overlapped_by(&turn, SECOND_ITEM, ITEM);
}

/// A runtime of the session replaced without being cleared: its tests run no
/// more for the session, and the clear of a stranded runtime drops exactly
/// those, keeping the current runtime's still-running test.
#[test]
fn a_replaced_runtime_clears_only_its_own_running_tests() {
    let (turn, worktree) = two_turns("reported-end-replaced-running");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    let root_key = turn.record(|record| record.engram.running_codex_tests[0].root_key.clone());
    turn.record_mut(|record| {
        record.engram.running_codex_tests.insert(
            0,
            EngramRunningCodexTest {
                key: "exec-earlier-runtime".to_owned(),
                runtime: RuntimeToken::Codex("replaced-runtime".to_owned()),
                root_key: root_key.clone(),
                execution_id: None,
            },
        );
    });
    let current = turn.record(|record| record.runtime.runtime_token());
    turn.record(|record| {
        assert_eq!(
            engram_carried_running_key(&record.engram, current.as_ref(), &root_key, "exec-new"),
            Some(ITEM.to_owned()),
            "only the current runtime's test overlaps a new check"
        );
    });

    turn.record_mut(|record| {
        engram_take_stranded_reported_ends(record);
    });
    turn.record(|record| {
        let keys = record
            .engram
            .running_codex_tests
            .iter()
            .map(|running| running.key.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            [ITEM],
            "the replaced runtime's test is gone, the current one stays"
        );
        assert_eq!(record.engram.carried_checks.len(), 1, "its carry stays too");
    });
}

/// The Codex runtime a still-running test ran under exits: its process went
/// with it, so it no longer counts as running, carried or not.
#[test]
fn a_runtime_exit_ends_a_still_running_tests_overlap() {
    let (turn, worktree) = two_turns("reported-end-exit-ends-running");
    start_test(&turn, &worktree, ITEM);
    assert_carried_at_close(&turn);
    turn.record(|record| {
        assert_eq!(record.engram.running_codex_tests.len(), 1);
        assert_eq!(record.engram.running_codex_tests[0].key, ITEM);
    });
    let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));

    turn.state
        .handle_runtime_exit_if_matches(&turn.session_id, &token, Some("the runtime exited"))
        .expect("the exit is handled");
    assert!(
        turn.record(|record| record.engram.running_codex_tests.is_empty()),
        "its runtime's exit ends it"
    );
}

/// The first turn's close carries the test it left running, as
/// `assert_carried_at_close` checks, and returns the holder's line.
fn holder_line_after_carry(turn: &EOCheckedTurn) -> String {
    assert_carried_at_close(turn);
    holder_line(turn)
}

/// What is not carried at a turn's close is closed with outcome Unknown as
/// before: a Codex command keyed by its own line, which names no one run, and
/// the test of a Claude or an ACP session, whose runtimes report no end after
/// their turn.
#[test]
fn only_a_codex_test_keyed_by_its_item_is_carried() {
    let cases: [(&str, Agent, &str); 3] = [
        ("reported-end-line-key", Agent::Codex, SIZE_TEST),
        ("reported-end-claude", Agent::Claude, ITEM),
        ("reported-end-acp", Agent::Cursor, ITEM),
    ];
    for (label, agent, key) in cases {
        let (turn, worktree) = two_turns_for(label, agent);
        start_test(&turn, &worktree, key);
        assert_eq!(
            turn.record(|record| record.engram.active_turn_checks.len()),
            1,
            "{label}: the check started"
        );
        let checkpoint = turn.finish();
        assert!(checkpoint.get("verification_evidence").is_none(), "{label}");
        assert!(
            turn.record(|record| record.engram.carried_checks.is_empty()),
            "{label}: not carried"
        );
        let line = holder_line(&turn);
        assert!(
            line.contains("no end was reported for it by the ordinary turn's end")
                && line.contains("closed with outcome Unknown"),
            "{label}: {line}"
        );
    }
}
