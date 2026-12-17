// Closing source changes use actual recorder snapshots and native registration.
// Artifacts here are fixture data, not evidence that Cargo or a producer ran.
use super::*;

const FOCUSED_ARGV: [&str; 3] = ["cargo", "test", "--lib"];
const COMMAND: &str = "node scripts/test-launcher.mjs focused --input commit -- cargo test --lib";

fn owner_envelope(directory: &FsPath) -> Value {
    let mut envelope = super::super::engram_source_command::source_envelope(directory, "clean");
    let commit = run_git_test_command_output(directory, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let tree = run_git_test_command_output(directory, &["rev-parse", "HEAD^{tree}"])
        .trim()
        .to_owned();
    assert!(
        run_git_test_command_output(directory, &["status", "--porcelain"]).is_empty(),
        "the scripted owner fixture only reports actual clean checkouts"
    );
    envelope["source"] = json!(format!("git-commit:{commit}"));
    envelope["tree"] = json!(tree);
    envelope["source_id"]["commit"] = json!(commit);
    envelope["source_id"]["tree"] = envelope["tree"].clone();
    envelope
}

struct OwnerCheckedTurn {
    turn: EOCheckedTurn,
    owner_reply: Arc<Mutex<Value>>,
}

impl std::ops::Deref for OwnerCheckedTurn {
    type Target = EOCheckedTurn;
    fn deref(&self) -> &EOCheckedTurn {
        &self.turn
    }
}

fn start_named(label: &str) -> OwnerCheckedTurn {
    let turn = prepare_named(label);
    turn.begin("Run the checks.");
    turn
}

fn prepare_named(label: &str) -> OwnerCheckedTurn {
    let turn = EOCheckedTurn::prepare_in(label, true, None, true);
    let EngramRootCapture::Recorded {
        workspace_id,
        state: EngramSourceRootState::Named,
        ..
    } = turn.state.engram_root_capture(&turn.session_id)
    else {
        panic!("the idle fixture already owns its confirmed named root");
    };
    // Git is fixture setup, outside the caller's production capture deadline.
    let owner_reply = Arc::new(Mutex::new(owner_envelope(FsPath::new(&workspace_id))));
    let reply = owner_reply.clone();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        // Keep production owner parsing, custody and scope rechecks. Only the
        // subprocess reply is scripted; the older content-v1 hook is disabled.
        inner.test_engram_source_capture = None;
        inner.test_observation_source_owner = Some(Arc::new(move |_, _, args, _, _| {
            if args[0] == "--version" {
                return Ok(super::super::engram_source_owner::source_owner_reply(args));
            }
            let envelope = reply.lock().unwrap();
            assert_eq!(
                envelope["root"],
                engram_exact_path_key(FsPath::new(&args[2])),
                "the scripted owner replies only for its measured named root"
            );
            Ok(super::super::engram_source_owner::source_owner_output(
                0,
                serde_json::to_vec(&*envelope).unwrap(),
            ))
        }));
    }
    OwnerCheckedTurn { turn, owner_reply }
}

fn root(turn: &EOCheckedTurn) -> PathBuf {
    turn.record(|record| PathBuf::from(&record.engram.observed_source_root().unwrap().root))
}

fn commit_content(turn: &OwnerCheckedTurn, content: &str) {
    let directory = root(turn);
    fs::write(directory.join("README.md"), content).unwrap();
    run_git_test_command(&directory, &["add", "README.md"]);
    run_git_test_command(&directory, &["commit", "--quiet", "-m", "fixture source"]);
    let envelope = owner_envelope(&directory);
    *turn.owner_reply.lock().unwrap() = envelope;
}

fn registered_check(turn: &EOCheckedTurn, key: &str) {
    registered_check_with_result_publication(turn, key, false);
}

struct OpenCheck {
    recorder: SessionRecorder,
    run_id: String,
    run_dir: PathBuf,
    started: String,
    commit: String,
    source: Value,
}

impl OpenCheck {
    async fn post(&self, app: &Router, turn: &EOCheckedTurn) -> (StatusCode, Value) {
        post_run(app, turn, &self.run_id, &self.run_dir).await
    }
}

async fn post_run(
    app: &Router,
    turn: &EOCheckedTurn,
    run: &str,
    directory: &FsPath,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"runId":run,"runDirectory":test_run_display_path(directory)}).to_string(),
        ))
        .unwrap();
    request_json(app, request).await
}

fn open_check(turn: &EOCheckedTurn, key: &str) -> OpenCheck {
    open_committed_check(turn, key, COMMAND)
}

const COMMITTED_FULL: &str = "node scripts/test-launcher.mjs full --input commit";

fn open_committed_check(turn: &EOCheckedTurn, key: &str, command: &str) -> OpenCheck {
    let directory = root(turn);
    assert!(run_git_test_command_output(&directory, &["status", "--porcelain"]).is_empty());
    let commit = run_git_test_command_output(&directory, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let source = owner_envelope(&directory)["source_id"].clone();
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(
            key,
            command,
            Some(command),
            Some(&directory.to_string_lossy()),
        )
        .unwrap();
    turn.wait_for_snapshots();
    let (run_id, run_dir, started) = write_committed_request(turn, command, &source);
    OpenCheck {
        recorder,
        run_id,
        run_dir,
        started,
        commit,
        source,
    }
}

fn write_committed_request(
    turn: &EOCheckedTurn,
    command: &str,
    source: &Value,
) -> (String, PathBuf, String) {
    let directory = root(turn);
    let started = test_run_timestamp();
    let run_id = format!("test-{}", Uuid::new_v4());
    let run_dir = EngramHost::run_artifact_directory(&directory)
        .unwrap()
        .join(&run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let request = json!({
        "runId": run_id, "root": directory.to_string_lossy(), "owner": turn.session_id,
        "creatorPid": std::process::id(), "started": started,
        "input": "commit", "full": command == COMMITTED_FULL, "detached": false,
        "sourceId": source,
        "stages": [{ "name": if command == COMMITTED_FULL { "rust-tests" } else { "focused" }, "command": FOCUSED_ARGV[0], "args": &FOCUSED_ARGV[1..] }],
    });
    fs::write(
        run_dir.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    (run_id, run_dir, started)
}

fn registered_check_with_result_publication(
    turn: &EOCheckedTurn,
    key: &str,
    after_completion: bool,
) {
    let check = open_check(turn, key);
    turn.state
        .register_test_run(
            &turn.session_id,
            RegisterTestRunRequest {
                run_id: check.run_id.clone(),
                run_directory: test_run_display_path(&check.run_dir),
            },
        )
        .unwrap();
    finish_registered_check(turn, key, check, after_completion);
    assert!(
        turn.record(|record| record
            .engram
            .active_turn_checks
            .iter()
            .any(|check| check.key == key && check.end.is_some() && !check.overlapped)),
        "the actual recorder retained a completed, non-overlapped check"
    );
}

fn finish_registered_check(
    turn: &EOCheckedTurn,
    key: &str,
    check: OpenCheck,
    after_completion: bool,
) {
    let OpenCheck {
        mut recorder,
        run_id,
        run_dir,
        started,
        commit,
        source,
    } = check;
    // The launcher registers before starting a stage; its request's earlier
    // start identifies the invocation, not the stage's execution interval.
    let stage_started = test_run_timestamp();
    let ended = test_run_timestamp();
    let results = json!({
        "runId": run_id, "state": "passed", "exitCode": 0,
        "started": started, "ended": ended,
        "sourceIdBefore": source, "sourceIdAfter": source,
        "stages": [{ "name": "focused", "state": "passed", "code": 0,
            "command": FOCUSED_ARGV, "started": stage_started, "ended": ended,
            "tests": { "runner": "cargo-libtest", "passed": 1, "failed": 0, "ignored": 0 } }],
        "input": { "kind": "commit", "commit": commit, "cleanBefore": true,
            "after": { "commit": commit, "clean": true, "paths": [] },
            "outcome": "clean", "eligible": true },
    });
    let publish_results = || {
        fs::write(
            run_dir.join("results.json"),
            serde_json::to_vec(&results).unwrap(),
        )
        .unwrap()
    };
    if !after_completion {
        publish_results();
    }
    recorder
        .command_completed_with_exit(
            key,
            COMMAND,
            &format!(
                "RUN {}\nfocused: passed (1 passed, 0 failed, 0 ignored)",
                test_run_display_path(&run_dir)
            ),
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    // Completing a recorder command attaches its locator and immediately
    // scans the artifacts. Delay terminal publication in the race fixture so
    // that scan cannot retain the completion before closing preparation.
    if after_completion {
        publish_results();
    }
    turn.wait_for_snapshots();
    let registration = turn.state.inner.lock().unwrap().test_run_registrations[&run_id].clone();
    assert!(registration.named_root.is_some());
    let prepared = engram_verification_record_prepare(&registration);
    assert!(
        matches!(prepared, EngramVerificationRecordPrepared::Ready(_)),
        "the registered owner-backed fixture prepares a complete record"
    );
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .any(|row| row
                .artifact
                .as_ref()
                .is_some_and(|artifact| artifact.run_id == run_id)),
        "the original launcher locator associated this registration with its command"
    );
}

#[test]
fn a_clean_registered_check_is_a_closing_baseline_without_a_prior_checkpoint() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-first-baseline");
    assert!(turn.record(|record| record.engram.runtime_checkpoint.is_none()));
    registered_check(&turn, "first-clean");
    let observation = turn.finish();
    assert!(
        observation["occurrence"]["source_change"].is_null(),
        "a clean registered baseline produces no source-change payload"
    );
}

#[test]
fn workspace_watcher_events_do_not_withhold_the_registered_closing_baseline() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-watcher-no-veto");
    let directory = root(&turn);
    let watched_root = normalize_user_facing_path(&fs::canonicalize(&directory).unwrap());
    let tracked = watched_root.join("README.md");
    let original = fs::read(&tracked).unwrap();
    let commit = run_git_test_command_output(&directory, &["rev-parse", "HEAD"])
        .trim()
        .to_owned();
    let source = owner_envelope(&directory)["source_id"].clone();
    let full_command = "node scripts/test-launcher.mjs full --input commit";

    // Start a registered full-launcher check (the exact command class that
    // previously received `watcher_fence` while `check.end.is_none()`).
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(
            "watcher-no-veto-full",
            full_command,
            Some(full_command),
            Some(&directory.to_string_lossy()),
        )
        .unwrap();
    turn.wait_for_snapshots();
    assert!(
        turn.record(|record| record
            .engram
            .active_turn_checks
            .iter()
            .any(|check| check.key == "watcher-no-veto-full" && check.end.is_none())),
        "full-launcher check must be open when watcher events arrive"
    );

    let started = test_run_timestamp();
    let run_id = format!("test-{}", Uuid::new_v4());
    let run_dir = EngramHost::run_artifact_directory(&directory)
        .unwrap()
        .join(&run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let rust_argv = ["cargo", "test", "--lib"];
    let vitest_argv = ["npx", "vitest", "run"];
    let request = json!({
        "runId": run_id, "root": directory.to_string_lossy(), "owner": turn.session_id,
        "creatorPid": std::process::id(), "started": started,
        "input": "commit", "full": true, "detached": false,
        "sourceId": source,
        "stages": [
            { "name": "rust-tests", "command": rust_argv[0], "args": &rust_argv[1..] },
            { "name": "vitest", "command": vitest_argv[0], "args": &vitest_argv[1..] }
        ],
    });
    fs::write(
        run_dir.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    turn.state
        .register_test_run(
            &turn.session_id,
            RegisterTestRunRequest {
                run_id: run_id.clone(),
                run_directory: test_run_display_path(&run_dir),
            },
        )
        .unwrap();

    // Deliver a tracked-file edit + restore and `.tmp/` SQLite churn through
    // the workspace watcher *after* the opening capture and *before* command
    // completion while the full-launcher check is active.
    let scopes = [WorkspaceFileWatchScope {
        root_path: watched_root.clone(),
        session_id: Some(turn.session_id.clone()),
    }];
    fs::write(&tracked, "transient\n").unwrap();
    let source_event = NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Content,
    )))
    .add_path(tracked.clone());
    let published = turn
        .state
        .process_workspace_watch_event(&source_event, &scopes);
    assert!(
        published
            .iter()
            .any(|change| change.path == tracked.to_string_lossy()),
        "normal UI watcher event stays delivered during an active full check"
    );
    fs::write(&tracked, &original).unwrap();
    let tmp_sqlite = watched_root
        .join(".tmp")
        .join("fixture")
        .join("test.sqlite-journal");
    let tmp_event = NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
        .add_path(tmp_sqlite);
    assert!(
        turn.state
            .process_workspace_watch_event(&tmp_event, &scopes)
            .is_empty(),
        "root .tmp/ SQLite churn is ignored at watcher ingress"
    );

    let stage_started = test_run_timestamp();
    let ended = test_run_timestamp();
    let results = json!({
        "runId": run_id, "state": "passed", "exitCode": 0,
        "started": started, "ended": ended,
        "sourceIdBefore": source, "sourceIdAfter": source,
        "stages": [
            { "name": "rust-tests", "state": "passed", "code": 0,
              "command": rust_argv, "started": stage_started, "ended": ended,
              "tests": { "runner": "cargo-libtest", "passed": 1, "failed": 0, "ignored": 0 } },
            { "name": "vitest", "state": "passed", "code": 0,
              "command": vitest_argv, "started": stage_started, "ended": ended,
              "tests": { "runner": "vitest", "passed": 1, "failed": 0, "ignored": 0 } }
        ],
        "input": { "kind": "commit", "commit": commit, "cleanBefore": true,
            "after": { "commit": commit, "clean": true, "paths": [] },
            "outcome": "clean", "eligible": true },
    });
    fs::write(
        run_dir.join("results.json"),
        serde_json::to_vec(&results).unwrap(),
    )
    .unwrap();
    recorder
        .command_completed_with_exit(
            "watcher-no-veto-full",
            full_command,
            &format!(
                "RUN {}\nrust-tests: passed exit=0\nvitest: passed exit=0",
                test_run_display_path(&run_dir)
            ),
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    turn.wait_for_snapshots();

    let registration = turn.state.inner.lock().unwrap().test_run_registrations[&run_id].clone();
    assert!(
        matches!(
            engram_verification_record_prepare(&registration),
            EngramVerificationRecordPrepared::Ready(_)
        ),
        "equal before/after complete source_id keeps the registered full run ready"
    );
    let prepared = turn
        .state
        .prepare_registered_check_notices(&turn.session_id);
    let baselines = {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let scope = EngramRuntimeClosingScope::capture(&inner, &turn.session_id).unwrap();
        registered_closing_baselines_locked(&inner, index, &prepared, &scope)
    };
    assert_eq!(
        baselines.len(),
        2,
        "watcher events during an active full check must not withhold the registered closing baseline"
    );
    let observation = turn.finish();
    assert!(
        observation["occurrence"]["source_change"].is_null(),
        "a clean registered full baseline with equal before/after source_id stays accepted"
    );
}

#[test]
fn native_completion_retained_after_preparation_preserves_the_registered_closing_baseline() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-native-completion-race");
    {
        let inner = turn.state.inner.lock().unwrap();
        turn.state.persist_internal_locked(&inner).unwrap();
    }
    {
        let connection = rusqlite::Connection::open(turn.state.persistence_path.as_path()).unwrap();
        let mut inner = turn.state.inner.lock().unwrap();
        bind_loaded_federation(
            &mut inner,
            &connection,
            turn.state.persistence_path.as_path(),
        )
        .unwrap();
    }
    registered_check_with_result_publication(&turn, "native-completion-race", true);
    let prepared = turn
        .state
        .prepare_registered_check_notices(&turn.session_id);
    let before = prepared
        .iter()
        .flat_map(|notice| &notice.runs)
        .map(|(run, _)| run.clone())
        .next()
        .expect("prepared original registration");
    assert!(before.native_origin.is_some());
    assert!(before.native_completion.is_none());
    let baselines = || {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let scope = EngramRuntimeClosingScope::capture(&inner, &turn.session_id).unwrap();
        registered_closing_baselines_locked(&inner, index, &prepared, &scope)
    };
    let original = baselines();
    assert_eq!(
        original.len(),
        2,
        "real registered check has both content endpoints"
    );
    // Drive the real scan between the off-lock preparation and closing CAS.
    // Its native completion is retained from the original provider/artifacts.
    turn.state.refresh_test_runs_with(&|_, _| false, &|_, _| {});
    let after = turn.state.inner.lock().unwrap().test_run_registrations[&before.run_id].clone();
    assert!(after.native_completion.is_some());
    assert_ne!(after, before);
    assert!(
        baselines() == original,
        "a factual completion append preserves the endpoints"
    );
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.test_run_registrations.update(&before.run_id, |run| {
            run.request_identity.push_str("-replaced");
        });
    }
    assert!(
        baselines().is_empty(),
        "an actual registration identity change still fences closing"
    );
}

#[test]
fn an_edit_after_a_registered_check_reports_a_real_comparison() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-edited-baseline");
    registered_check(&turn, "before-edit");
    let before = turn.record(|record| {
        record
            .engram
            .active_turn_checks
            .iter()
            .find(|check| check.key == "before-edit")
            .unwrap()
            .end
            .as_ref()
            .unwrap()
            .end_basis
            .wait_until(std::time::Instant::now())
            .flatten()
            .unwrap()
    });
    commit_content(&turn, "changed after the check\n");
    let observation = turn.finish();
    let change = &observation["occurrence"]["source_change"];
    assert_eq!(change["detection"], "content_comparison");
    assert!(
        change["baseline"]["source_id"] == serde_json::to_value(before.source_id.unwrap()).unwrap(),
        "the original complete owner identity supplies the baseline"
    );
    assert!(
        change["baseline"]["source_id"] != change["sighting"]["source_basis"]["source_id"],
        "the post-check edit changes the complete owner identity"
    );
}

#[test]
fn every_registered_check_is_compared_even_when_the_source_returns_to_its_first_content() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-reverted-baseline");
    let original = fs::read_to_string(root(&turn).join("README.md")).unwrap();
    registered_check(&turn, "first-content");
    commit_content(&turn, "intermediate checked content\n");
    registered_check(&turn, "intermediate-content");
    commit_content(&turn, &original);
    registered_check(&turn, "first-content-again");
    let observation = turn.finish();
    let change = &observation["occurrence"]["source_change"];
    assert_eq!(change["detection"], "content_comparison");
    assert!(
        change["baseline"]["source_id"] != change["sighting"]["source_basis"]["source_id"],
        "the intermediate checked identity remains distinct after a revert"
    );
}

#[test]
fn no_registered_check_keeps_the_missing_baseline_assumption() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-absent-baseline");
    let observation = turn.finish();
    assert_eq!(
        observation["occurrence"]["source_change"]["detection"],
        "assumed_missing_baseline"
    );
}

fn assert_retained_failed_closings_do_not_disable_a_new_checks_baseline(
    terminal: bool,
    other_claim: bool,
) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named(&format!("retained-closing-{terminal}-{other_claim}"));
    registered_check(&turn, "new-clean-check");
    let prepared = turn
        .state
        .prepare_registered_check_notices(&turn.session_id);
    let historical = {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let scope = EngramRuntimeClosingScope::capture(&inner, &turn.session_id).unwrap();
        let mut trace = inner.sessions[index]
            .engram
            .unadmitted_active_turn
            .clone()
            .unwrap();
        trace.host_turn_ref.push_str("-predecessor");
        trace.generation = trace.generation.saturating_sub(1);
        trace.commands.clear();
        let mut job = EngramRuntimeClosingJob::new(trace, None, scope.clone());
        if other_claim {
            job.scope
                .binding
                .as_mut()
                .unwrap()
                .claim_id
                .push_str("-previous");
        }
        job.terminal_failure = terminal.then(|| "retained scope-change failure".into());
        inner.sessions[index]
            .engram
            .unadmitted_closing_jobs
            .push(job.clone());
        let endpoints = registered_closing_baselines_locked(&inner, index, &prepared, &scope);
        assert_eq!(
            endpoints.len(),
            if terminal { 2 } else { 0 },
            "terminal={terminal}, other_claim={other_claim}"
        );
        job
    };
    if terminal {
        let observation = turn.finish();
        assert!(
            observation["occurrence"]["source_change"].is_null(),
            "a terminal earlier report does not invent a source change"
        );
        assert!(
            turn.record(|record| record.engram.unadmitted_closing_jobs.contains(&historical)),
            "the historical failure remains available as a diagnostic"
        );
    }
    // The pending case checks selection without starting that older job's
    // worker or manufacturing a successful observation for it.
}

#[test]
fn retained_failed_closings_do_not_disable_a_new_checks_baseline_terminal_same_claim() {
    assert_retained_failed_closings_do_not_disable_a_new_checks_baseline(true, false);
}

#[test]
fn retained_failed_closings_do_not_disable_a_new_checks_baseline_terminal_other_claim() {
    assert_retained_failed_closings_do_not_disable_a_new_checks_baseline(true, true);
}

#[test]
fn retained_failed_closings_do_not_disable_a_new_checks_baseline_pending_same_claim() {
    assert_retained_failed_closings_do_not_disable_a_new_checks_baseline(false, false);
}

#[test]
fn a_registered_check_with_failed_source_capture_keeps_the_assumption() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-failed-baseline");
    registered_check(&turn, "failed-source");
    turn.record_mut(|record| {
        let check = record
            .engram
            .active_turn_checks
            .iter_mut()
            .find(|check| check.key == "failed-source")
            .unwrap();
        check.end.as_mut().unwrap().end_basis = EngramBasisCapture::settled(None);
    });
    let observation = turn.finish();
    assert_eq!(
        observation["occurrence"]["source_change"]["detection"],
        "assumed_missing_baseline"
    );
}

#[test]
fn an_unregistered_check_does_not_erase_the_unknown_prefix() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("unregistered-baseline");
    let directory = root(&turn);
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(
            "unregistered",
            SIZE_TEST,
            Some(SIZE_TEST),
            Some(&directory.to_string_lossy()),
        )
        .unwrap();
    turn.wait_for_snapshots();
    recorder
        .command_completed_with_exit(
            "unregistered",
            SIZE_TEST,
            "running 1 test\ntest result: ok. 1 passed",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    turn.wait_for_snapshots();
    let observation = turn.finish();
    assert_eq!(
        observation["occurrence"]["source_change"]["detection"],
        "assumed_missing_baseline"
    );
}

fn assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption(mismatch: &str) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    eprintln!("REGISTERED_BASELINE_CASE {mismatch}");
    let turn = start_named(&format!("registered-{mismatch}"));
    registered_check(&turn, "scoped-check");
    match mismatch {
        "claim-fence" => {
            let mut inner = turn.state.inner.lock().unwrap();
            let id = inner.test_run_registrations.keys().next().unwrap().clone();
            inner
                .test_run_registrations
                .update(&id, |run| {
                    run.work_binding.as_mut().unwrap().claim_fence += 1
                })
                .unwrap();
        }
        "rejected-receipt" => {
            let mut inner = turn.state.inner.lock().unwrap();
            let id = inner.test_run_registrations.keys().next().unwrap().clone();
            inner
                .test_run_registrations
                .update(&id, |run| {
                    run.verification_record = Some(TestRunVerificationAck::Rejected {
                        detail: "fixture producer refusal".into(),
                        producer_body_digest: None,
                    });
                })
                .unwrap();
        }
        "dirty-input" => {
            let directory = turn
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .values()
                .next()
                .unwrap()
                .run_directory
                .clone();
            let path = PathBuf::from(directory).join("results.json");
            let mut results: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            results["input"]["outcome"] = json!("input_changed");
            results["input"]["after"]["clean"] = json!(false);
            results["input"]["after"]["paths"] = json!([{ "status": " M", "path": "README.md" }]);
            results["input"]["eligible"] = json!(false);
            fs::write(path, serde_json::to_vec(&results).unwrap()).unwrap();
        }
        "missing-earlier-check" => turn.record_mut(|record| {
            let trace = record.engram.unadmitted_active_turn.as_mut().unwrap();
            let mut earlier = trace.commands[0].clone();
            earlier.tool_key = "discarded-earlier-check".into();
            // It represents a different observed command whose source
            // snapshots are no longer retained, not a duplicate wire ID.
            earlier.check.host_check_id.push_str("-earlier");
            trace.commands.insert(0, earlier);
        }),
        _ => turn.record_mut(|record| {
            let check = record
                .engram
                .active_turn_checks
                .iter_mut()
                .find(|check| check.key == "scoped-check")
                .unwrap();
            if mismatch == "overlap" {
                check.overlapped = true;
                return;
            }
            let end = check.end.as_mut().unwrap();
            if mismatch == "pending" {
                end.end_basis = Arc::new(EngramBasisCapture::default());
            } else {
                let mut source = end
                    .end_basis
                    .wait_until(std::time::Instant::now())
                    .flatten()
                    .unwrap();
                if mismatch == "generation" {
                    source.source_root_generation = Some(999);
                } else {
                    source.workspace_id.push_str("-other");
                }
                end.end_basis = EngramBasisCapture::settled(Some(source));
            }
        }),
    }
    turn.record(|record| {
        let trace = record.engram.unadmitted_active_turn.as_ref().unwrap();
        let ids = trace
            .commands
            .iter()
            .map(|command| command.check.host_check_id.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(
            ids.len(),
            trace.commands.len(),
            "{mismatch}: distinct observed commands"
        );
    });
    let observation = turn.finish();
    assert_eq!(
        observation["occurrence"]["source_change"]["detection"], "assumed_missing_baseline",
        "{mismatch}: an incomplete registered scope keeps the baseline unknown"
    );
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_pending() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption("pending");
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_generation() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption("generation");
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_workspace() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption("workspace");
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_overlap() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption("overlap");
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_claim_fence() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption("claim-fence");
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_rejected_receipt() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption("rejected-receipt");
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_dirty_input() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption("dirty-input");
}

#[test]
fn incomplete_or_changed_registered_check_scope_keeps_the_assumption_missing_earlier_check() {
    assert_incomplete_or_changed_registered_check_scope_keeps_the_assumption(
        "missing-earlier-check",
    );
}

#[test]
fn the_registered_closing_measurements_survive_job_serialization_without_retimestamping() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("registered-durable-baseline");
    registered_check(&turn, "durable-check");
    let prepared = turn
        .state
        .prepare_registered_check_notices(&turn.session_id);
    let job = {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let scope = EngramRuntimeClosingScope::capture(&inner, &turn.session_id).unwrap();
        let trace = inner.sessions[index]
            .engram
            .unadmitted_active_turn
            .clone()
            .unwrap();
        let baselines = registered_closing_baselines_locked(&inner, index, &prepared, &scope);
        assert_eq!(
            baselines.len(),
            2,
            "actual start and after measurements are both retained"
        );
        assert!(
            baselines
                .iter()
                .all(|basis| basis.endpoint.source_id.is_some()
                    && basis.endpoint.source_revision.is_empty()),
            "new closing baselines retain owner identity"
        );
        let mut job = EngramRuntimeClosingJob::new(trace, None, scope);
        job.registered_check_baselines = baselines;
        job
    };
    let mut wire = serde_json::to_value(&job).unwrap();
    let restored: EngramRuntimeClosingJob = serde_json::from_value(wire.clone()).unwrap();
    assert!(
        restored.registered_check_baselines == job.registered_check_baselines,
        "job serialization preserves the complete retained endpoints"
    );
    let mut old = wire.clone();
    for basis in old["registered_check_baselines"].as_array_mut().unwrap() {
        basis["endpoint"]
            .as_object_mut()
            .unwrap()
            .remove("source_id");
        basis["endpoint"]["source_revision"] = json!("content-v1:stored-historical-baseline");
    }
    let historical: EngramRuntimeClosingJob = serde_json::from_value(old).unwrap();
    assert!(
        historical
            .registered_check_baselines
            .iter()
            .all(|basis| basis.endpoint.source_id.is_none()
                && basis.endpoint.source_revision == "content-v1:stored-historical-baseline")
    );
    wire.as_object_mut()
        .unwrap()
        .remove("registered_check_baselines");
    let historical: EngramRuntimeClosingJob = serde_json::from_value(wire).unwrap();
    assert!(
        historical.registered_check_baselines.is_empty(),
        "old jobs never invent check measurements"
    );
}

fn register_plain_worker(turn: &EOCheckedTurn, writer: &str) -> (String, PathBuf, String) {
    let root = root(turn);
    let run = format!("test-{}", Uuid::new_v4());
    let directory = EngramHost::run_artifact_directory(&root)
        .unwrap()
        .join(&run);
    fs::create_dir_all(&directory).unwrap();
    let started = test_run_timestamp();
    let request = json!({
        "runId":run, "root":root, "owner":writer, "creatorPid":std::process::id(),
        "started":started, "full":false, "detached":true,
        "stages":[{"name":"focused","command":FOCUSED_ARGV[0],"args":&FOCUSED_ARGV[1..]}]
    });
    fs::write(
        directory.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let locator = test_run_display_path(&directory);
    let ack = turn
        .state
        .register_test_run(
            writer,
            RegisterTestRunRequest {
                run_id: run.clone(),
                run_directory: locator,
            },
        )
        .unwrap();
    assert!(ack.registered);
    (run, directory, started)
}

fn settle_plain_worker(turn: &EOCheckedTurn, worker: &str, dir: &FsPath, started: &str) {
    fs::write(
        dir.join("results.json"),
        json!({"runId":worker,"state":"passed",
            "started":started,"ended":test_run_timestamp(),"exitCode":0,
            "stages":[{"name":"focused","state":"passed","code":0,"cleanup":{"state":"reaped"}}]
        })
        .to_string(),
    )
    .unwrap();
    turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});
}

fn detached_request(turn: &EOCheckedTurn, dir: &FsPath, argv: &[&str]) -> (String, PathBuf) {
    let root = root(turn);
    let run = format!("test-{}", Uuid::new_v4());
    let directory = dir.with_file_name(&run);
    fs::create_dir(&directory).unwrap();
    let request = json!({
        "runId":run,"owner":turn.session_id,"root":root,"creatorPid":std::process::id(),
        "started":test_run_timestamp(),"input":"commit","full":false,"detached":true,
        "notifyTo":"coordinator","stages":[{
            "name":"focused","command":argv[0],"args":&argv[1..]
        }]
    });
    fs::write(directory.join("request.json"), request.to_string()).unwrap();
    (run, directory)
}

fn launcher_in_other_checkout(turn: &EOCheckedTurn, args: &str) -> String {
    let script = root(turn).join("scripts/test-launcher.mjs");
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    fs::write(&script, "// launcher fixture\n").unwrap();
    let script = test_run_display_path(&script);
    let main = test_run_display_path(&turn.root);
    format!("pushd \"{main}\" && node \"{script}\" {args}")
}

#[test]
fn detached_plain_writer_blocks_gemini_post_during_late_command_resolution() {
    gemini_launcher_post(GeminiLaunchFrame::Progress);
    gemini_launcher_post(GeminiLaunchFrame::Description);
}

#[test]
fn detached_plain_writer_settling_during_gemini_thinking_flush_blocks_original_post() {
    gemini_launcher_post(GeminiLaunchFrame::Start);
}

enum GeminiLaunchFrame {
    Start,
    Progress,
    Description,
}

fn gemini_launcher_post(launch: GeminiLaunchFrame) {
    use crate::test_run::TEST_BEFORE_LATE_COMMAND_TARGET;
    let first_frame = matches!(launch, GeminiLaunchFrame::Start);
    let publishes_card = !matches!(launch, GeminiLaunchFrame::Description);
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = std::rc::Rc::new(EOCheckedTurn::start_named_for(
        "plain-gemini",
        Agent::Gemini,
    ));
    let writer = other_session_in_worktree(&turn);
    let (worker, dir, started) = register_plain_worker(&turn, &writer);
    let (input, _rx) = mpsc::channel();
    let mut acp = AcpTurnState::default();
    let mut recorder = turn.recorder();
    let mut update = |frame: Value| {
        handle_acp_session_update(
            &frame,
            &turn.state,
            &turn.session_id,
            &input,
            &mut acp,
            &mut recorder,
            AcpAgent::Gemini,
        )
        .unwrap();
    };
    let cwd = test_run_display_path(&root(&turn));
    if !first_frame {
        update(json!({
            "sessionUpdate":"tool_call", "toolCallId":"late", "title":"Run command",
            "kind":"execute", "status":"pending", "rawInput":{"cwd":cwd}
        }));
        settle_plain_worker(&turn, &worker, &dir, &started);
    }
    let (run, directory) = detached_request(&turn, &dir, &FOCUSED_ARGV);
    let app = app_router(turn.state.clone());
    let runtime = std::rc::Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let post = {
        let turn = turn.clone();
        let app = app.clone();
        let runtime = runtime.clone();
        move || {
            let (status, body) = runtime.block_on(post_run(&app, &turn, &run, &directory));
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(
                !body["error"].as_str().unwrap().contains("ambiguous"),
                "{body}"
            );
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("detached plain worker")
            );
            assert!(
                !turn
                    .state
                    .inner
                    .lock()
                    .unwrap()
                    .test_run_registrations
                    .contains_key(&run)
            );
        }
    };
    // An in-progress update publishes its Running card before resolving
    // the target. A statusless description does not change the card.
    const LAUNCH: &str = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
    let other = detached_request(&turn, &dir, &["cargo", "test", "--bins"]);
    let during_resolution = {
        let turn = turn.clone();
        let runtime = runtime.clone();
        let app = app.clone();
        let blocked = post.clone();
        move || {
            turn.record(|record| {
                assert!(record.pending_launcher_outputs.is_empty());
                assert_eq!(
                    record.session.messages.iter().any(|message| matches!(
                        message, Message::Command { command, status: CommandStatus::Running, .. }
                        if command == LAUNCH
                    )),
                    publishes_card
                );
            });
            blocked();
            let (status, body) = runtime.block_on(post_run(&app, &turn, &other.0, &other.1));
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
    };
    update(json!({"sessionUpdate":"agent_thought_chunk","content":{"text":"Preparing command"}}));
    let during_flush = {
        let turn = turn.clone();
        let directory = dir.clone();
        let blocked = post.clone();
        move || {
            turn.record(|record| {
                assert!(record.pending_launcher_outputs.is_empty());
                assert!(matches!(
                    record.session.messages.last(),
                    Some(Message::Thinking { .. })
                ));
                assert!(!record.session.messages.iter().any(|message| matches!(
                    message, Message::Command { command, .. } if command == LAUNCH
                )));
            });
            if first_frame {
                settle_plain_worker(&turn, &worker, &directory, &started);
            }
            blocked();
        }
    };
    TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| *slot.borrow_mut() = Some(Box::new(during_flush)));
    if publishes_card {
        crate::turn::recorders::TEST_RECORDER_AFTER_COMMAND_STARTED_CARD.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(during_resolution));
        });
    } else {
        TEST_BEFORE_LATE_COMMAND_TARGET.set(Some(Box::new(during_resolution)));
    }
    let mut frame = json!({
        "sessionUpdate":"tool_call_update", "toolCallId":"late", "title":"Run command",
        "kind":"execute", "rawInput":{
            "cwd":cwd, "CommandLine":LAUNCH
        }
    });
    if first_frame {
        frame["sessionUpdate"] = json!("tool_call");
    }
    if publishes_card {
        frame["status"] = json!("in_progress");
    }
    update(frame.clone());
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));
    if publishes_card {
        crate::turn::recorders::TEST_RECORDER_AFTER_COMMAND_STARTED_CARD.with(|slot| {
            assert!(slot.borrow_mut().take().is_none());
        });
    } else {
        assert!(TEST_BEFORE_LATE_COMMAND_TARGET.take().is_none());
    }
    post();
    if first_frame {
        update(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"late","status":"cancelled"}),
        );
        frame["toolCallId"] = json!("fresh");
        update(frame);
        let (run, directory) = detached_request(&turn, &dir, &FOCUSED_ARGV);
        let (status, body) = runtime.block_on(post_run(&app, &turn, &run, &directory));
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

#[test]
fn detached_plain_writer_settling_during_claude_native_start_blocks_original_post() {
    claude_native_overlap(false);
}

#[test]
fn detached_plain_writer_settling_during_preceding_claude_tool_blocks_bash_post() {
    claude_native_overlap(true);
}

fn claude_native_overlap(preceding_tool: bool) {
    use crate::turn::recorders::TEST_AFTER_NATIVE_TOOL_START;
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = std::rc::Rc::new(EOCheckedTurn::start_named_for(
        if preceding_tool {
            "plain-claude-frame"
        } else {
            "plain-claude"
        },
        Agent::Claude,
    ));
    let mut reader = preceding_tool
        .then(|| super::claude_runtime_turns::ClaudeReaderOn::on_current_prompt(&turn));
    let mut recorder = turn.recorder();
    // Bash reports no cwd. After a successful cd, both the session workdir
    // and the named linked worktree are possible. Only the latter overlaps.
    let cd = format!("cd \"{}\"", test_run_display_path(&root(&turn)));
    recorder.command_started("cd", &cd).unwrap();
    recorder
        .command_completed_with_exit(
            "cd",
            &cd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    let writer = other_session_in_worktree(&turn);
    let (worker, dir, started) = register_plain_worker(&turn, &writer);
    let (run, directory) = detached_request(&turn, &dir, &FOCUSED_ARGV);
    let app = app_router(turn.state.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let post = std::rc::Rc::new({
        let turn = turn.clone();
        move |id: &str, path: &FsPath| runtime.block_on(post_run(&app, &turn, id, path))
    });
    let blocked = {
        let turn = turn.clone();
        let post = post.clone();
        move || {
            let (status, body) = post(&run, &directory);
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("detached plain worker"),
                "{body}"
            );
            assert!(
                !body["error"].as_str().unwrap().contains("ambiguous"),
                "{body}"
            );
            assert!(
                !turn
                    .state
                    .inner
                    .lock()
                    .unwrap()
                    .test_run_registrations
                    .contains_key(&run)
            );
        }
    };
    let during_native_start = {
        let turn = turn.clone();
        let dir = dir.clone();
        let blocked = blocked.clone();
        move || {
            assert!(turn.record(|r| r.pending_launcher_outputs.is_empty()));
            settle_plain_worker(&turn, &worker, &dir, &started);
            blocked();
        }
    };
    TEST_AFTER_NATIVE_TOOL_START.set(Some(Box::new(during_native_start)));
    let mut parser = ClaudeTurnState::default();
    let mut receive = |message: Value| {
        if let Some(reader) = reader.as_mut() {
            reader.feed(message);
        } else {
            handle_claude_event(&message, &mut None, &mut parser, &mut recorder).unwrap();
        }
    };
    let bash = |id: &str, command: &str| {
        json!({"type":"assistant","message":{"content":[{
            "type":"tool_use","name":"Bash","id":id,
            "input":{"command":command}
        }]}})
    };
    let args = "focused --input commit --detach --notify coordinator -- cargo test --lib";
    let start = |id: &str| bash(id, &format!("node scripts/test-launcher.mjs {args}"));
    let mut frame = start("exposed");
    if preceding_tool {
        frame["message"]["content"].as_array_mut().unwrap().insert(
            0,
            json!({"type":"tool_use","id":"earlier","name":"Read","input":{"file_path":"file"}}),
        );
    }
    receive(frame);
    assert!(TEST_AFTER_NATIVE_TOOL_START.take().is_none());
    blocked();
    let refused = |id: &str| {
        json!({"type":"user","message":{"role":"user","content":[{
            "type":"tool_result","tool_use_id":id,"is_error":true,"content":"registration refused"
        }]}})
    };
    receive(refused("exposed"));
    if preceding_tool {
        // The same possible directories matter if the writer starts after
        // placement. The earlier refusals must not have published an ACK.
        receive(start("already-open"));
        let (later, directory, since) = register_plain_worker(&turn, &writer);
        settle_plain_worker(&turn, &later, &directory, &since);
        blocked();
        receive(refused("already-open"));
    }
    let command = if preceding_tool {
        // The launcher runs stages in its script's checkout even though the
        // one-call directory prevents verification placement there.
        bash("unplaced", &launcher_in_other_checkout(&turn, args))
    } else {
        // A failed move back to main leaves the linked checkout possible.
        let main = test_run_display_path(&turn.root);
        receive(bash("move", &format!("cd \"{main}\"")));
        receive(json!({"type":"user","message":{"role":"user","content":[{
            "type":"tool_result","tool_use_id":"move","is_error":true,"content":"cd failed"
        }]}}));
        start("unplaced")
    };
    let (later, directory, since) = register_plain_worker(&turn, &writer);
    receive(command);
    settle_plain_worker(&turn, &later, &directory, &since);
    blocked();
    receive(refused("unplaced"));
    if preceding_tool {
        #[cfg(unix)]
        {
            // Both names are local aliases. Only the one that Node resolves
            // to the linked checkout can have made this POST.
            let main = turn.root.join("scripts/test-launcher.mjs");
            fs::create_dir_all(main.parent().unwrap()).unwrap();
            fs::write(&main, "// launcher fixture\n").unwrap();
            let alias = |id: &str, target: PathBuf| {
                let file = turn.root.join(id).join("scripts/test-launcher.mjs");
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(target, &file).unwrap();
                bash(
                    id,
                    &format!("node \"{}\" {args}", test_run_display_path(&file)),
                )
            };
            let (later, directory, since) = register_plain_worker(&turn, &writer);
            receive(alias(
                "linked-alias",
                root(&turn).join("scripts/test-launcher.mjs"),
            ));
            receive(alias("main-alias", main));
            settle_plain_worker(&turn, &later, &directory, &since);
            blocked();
            receive(refused("linked-alias"));
            receive(refused("main-alias"));
        }
    } else {
        // A computed move leaves no finite set of possible shell directories.
        receive(bash("computed", r#"cd "$OTHER""#));
        receive(json!({"type":"user","message":{"role":"user","content":[{
            "type":"tool_result","tool_use_id":"computed","is_error":false,"content":""
        }]}}));
        let (later, directory, since) = register_plain_worker(&turn, &writer);
        receive(start("unknown"));
        settle_plain_worker(&turn, &later, &directory, &since);
        blocked();
        receive(refused("unknown"));
    }
    receive(start("fresh"));
    let (fresh, path) = detached_request(&turn, &dir, &FOCUSED_ARGV);
    let (status, body) = post(&fresh, &path);
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn detached_plain_writer_codex_delta_distinguishes_fresh_post_before_completion() {
    codex_overlapping_launches(false).await;
}

#[tokio::test]
async fn detached_plain_writer_before_deferred_codex_turn_proof_still_blocks_post() {
    codex_overlapping_launches(true).await;
}

async fn codex_overlapping_launches(deferred: bool) {
    use crate::turn::recorders::TEST_AFTER_NATIVE_TOOL_START;
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = std::rc::Rc::new(start_named("plain-codex-delta"));
    let root = root(&turn);
    let writer = other_session_in_worktree(&turn);
    let (runtime, generation) = turn.record(|record| {
        let SessionRuntime::Codex(handle) = &record.runtime else {
            panic!("Codex fixture")
        };
        (
            handle.shared_session.as_ref().unwrap().runtime.clone(),
            record.active_turn_generation,
        )
    });
    let thread = "plain-thread";
    let native_turn = "plain-turn";
    runtime.sessions.lock().unwrap().insert(
        turn.session_id.clone(),
        SharedCodexSessionState {
            thread_id: Some(thread.into()),
            turn_id: (!deferred).then(|| native_turn.into()),
            turn_started: !deferred,
            active_turn_generation: Some(generation),
            ..Default::default()
        },
    );
    runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.into(), turn.session_id.clone());
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let receive = |message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &turn.state,
            &runtime.runtime_id,
            &pending,
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .unwrap();
    };
    let rpc = deferred.then(|| {
        let mut wire = Vec::new();
        handle_shared_codex_start_turn(
            &mut wire,
            &pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            thread,
            None,
            CodexPromptCommand {
                active_turn_generation: generation,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: vec![],
                cwd: root.to_string_lossy().into_owned(),
                model: "gpt-5.4".into(),
                prompt: "Run the focused check".into(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .unwrap();
        let request: Value = serde_json::from_slice(&wire).unwrap();
        receive(json!({"method":"turn/started","params":{"threadId":thread,"turn":{}}}));
        request["id"].clone()
    });
    let dispatch = |method: &str, mut params: Value| {
        params["threadId"] = json!(thread);
        params["turnId"] = json!(native_turn);
        receive(json!({"method":method,"params":params}));
    };
    let command = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
    let launch = |key: &str, command: &str| {
        dispatch(
            "item/started",
            json!({"item":{
                "type":"commandExecution","id":key,"cwd":root,"command":command,"status":"inProgress"
            }}),
        )
    };
    let start = |key: &str| launch(key, command);
    let unplaced = deferred.then(|| {
        launcher_in_other_checkout(
            &turn,
            "focused --input commit --detach --notify coordinator -- cargo test --tests",
        )
    });
    start("earlier");
    let (worker, dir, started) = register_plain_worker(&turn, &writer);
    if deferred {
        start("exposed");
        launch("unplaced", unplaced.as_deref().unwrap());
        assert!(turn.record(|record| record.pending_launcher_outputs.is_empty()));
        settle_plain_worker(&turn, &worker, &dir, &started);
    } else {
        // Confirmed item. Settle between native observation and the card.
        let turn = turn.clone();
        let dir = dir.clone();
        TEST_AFTER_NATIVE_TOOL_START.set(Some(Box::new(move || {
            settle_plain_worker(&turn, &worker, &dir, &started);
        })));
        start("exposed");
        assert!(TEST_AFTER_NATIVE_TOOL_START.take().is_none());
    }
    // On macOS the displayed /tmp or /var alias must not replace the
    // canonical /private path used for registration and exposure.
    let canonical = engram_exact_path_key(&fs::canonicalize(&root).unwrap());

    let prepare = |argv: &[&str]| detached_request(&turn, &dir, argv);
    let app = app_router(turn.state.clone());
    let (early_run, early_dir) = prepare(&FOCUSED_ARGV);
    if let Some(id) = rpc {
        // A different argv isolates the one-call launch. It has a known
        // script checkout but no verification placement, even after proof.
        let (one_run, one_dir) = prepare(&["cargo", "test", "--tests"]);
        let one_call_blocked = || async {
            let (status, body) = post_run(&app, &turn, &one_run, &one_dir).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("detached plain worker"),
                "{body}"
            );
            assert!(
                !turn
                    .state
                    .inner
                    .lock()
                    .unwrap()
                    .test_run_registrations
                    .contains_key(&one_run)
            );
        };
        one_call_blocked().await;
        // Registration can arrive while the matching item/started is
        // buffered for turn proof. It must not publish a replayable ACK.
        let (status, body) = post_run(&app, &turn, &early_run, &early_dir).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["error"].as_str().unwrap().contains("ambiguous"));
        {
            let inner = turn.state.inner.lock().unwrap();
            assert!(!inner.test_run_registrations.contains_key(&early_run));
            assert!(
                inner
                    .test_run_observations
                    .values()
                    .all(|row| row.artifact.is_none())
            );
        }
        // A queued exposure is specific to the launcher's command.
        let (other, other_dir) = prepare(&["cargo", "test", "--bins"]);
        let (status, body) = post_run(&app, &turn, &other, &other_dir).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        receive(json!({"id":id,"result":{"turn":{"id":native_turn}}}));
        let guard = phase_sync::PollGuard::new();
        while runtime.sessions.lock().unwrap()[&turn.session_id]
            .turn_id
            .as_deref()
            != Some(native_turn)
        {
            guard.wait("turn/start reply reconciles original launcher generation");
        }
        one_call_blocked().await;
        dispatch(
            "item/completed",
            json!({"item":{"type":"commandExecution","id":"unplaced",
            "command":unplaced,"status":"failed","exitCode":1}}),
        );
    }
    start("fresh");
    let (run, directory) = prepare(&FOCUSED_ARGV);
    let delta = |id: &str, text: &str| {
        dispatch(
            "item/commandExecution/outputDelta",
            json!({"itemId":id,"delta":text}),
        )
    };
    let line = format!("RUN {}\n", test_run_display_path(&directory));
    delta("other", &line);
    start("conflicting");
    delta("conflicting", &line);
    delta(
        "conflicting",
        &format!("RUN {}\n", test_run_display_path(&dir)),
    );
    delta("fresh", "RU");
    let (status, body) = post_run(&app, &turn, &run, &directory).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("ambiguous"));
    delta("fresh", &line[2..]);
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .all(|row| row.artifact.is_none()),
        "an open item must not gain permanent artifact custody"
    );
    let (status, body) = post_run(&app, &turn, &run, &directory).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (prior, (old_run, old_directory)) in [
        ("earlier", prepare(&FOCUSED_ARGV)),
        ("exposed", (early_run, early_dir)),
    ] {
        delta(
            prior,
            &format!("RUN {}\n", test_run_display_path(&old_directory)),
        );
        let (status, body) = post_run(&app, &turn, &old_run, &old_directory).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(!body["error"].as_str().unwrap().contains("ambiguous"));
        assert!(
            !turn
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(&old_run)
        );
    }
    assert_eq!(
        turn.record(|record| record
            .pending_launcher_outputs
            .values()
            .filter(|output| output.plain_overlap(&canonical) == Some(true))
            .count()),
        2
    );
    for key in ["earlier", "exposed", "conflicting", "fresh"] {
        dispatch(
            "item/completed",
            json!({"item":{"type":"commandExecution","id":key,
            "command":command,"status":"failed","exitCode":1}}),
        );
    }
    turn.wait_for_snapshots();
    turn.finish();
}

#[test]
fn detached_plain_writer_after_accepted_post_before_check_installation() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = std::rc::Rc::new(start_named("plain-before-install"));
    let writer = other_session_in_worktree(&turn);
    let directory = root(&turn);
    let source = owner_envelope(&directory)["source_id"].clone();
    let commit = source["commit"].as_str().unwrap().to_owned();
    let (send, receive) = std::sync::mpsc::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let app = app_router(turn.state.clone());
    let post = {
        let turn = turn.clone();
        move |run: &str, dir: &FsPath| {
            let (status, body) = runtime.block_on(post_run(&app, &turn, run, dir));
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
    };
    // The foreground POST wins admission while its start handler is
    // publishing the Running card. The worker comes and goes in that gap.
    let during_start = {
        let turn = turn.clone();
        let source = source.clone();
        move || {
            assert!(turn.record(|r| r.engram.active_turn_checks.is_empty()));
            let (run, dir, started) = write_committed_request(&turn, COMMAND, &source);
            post(&run, &dir);
            let (worker, worker_dir, worker_start) = register_plain_worker(&turn, &writer);
            settle_plain_worker(&turn, &worker, &worker_dir, &worker_start);
            post(&run, &dir);
            send.send((run, dir, started)).unwrap();
        }
    };
    crate::turn::recorders::TEST_RECORDER_AFTER_COMMAND_STARTED_CARD.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(during_start));
    });
    let mut recorder = turn.recorder();
    let key = "early-post";
    recorder
        .command_started_in(
            key,
            COMMAND,
            Some(COMMAND),
            Some(&directory.to_string_lossy()),
        )
        .unwrap();
    let (run_id, run_dir, started) = receive.try_recv().unwrap();
    turn.wait_for_snapshots();
    let check = OpenCheck {
        recorder,
        run_id,
        run_dir,
        started,
        commit,
        source,
    };
    assert!(turn.record(
        |record| record.engram.active_turn_checks.iter().any(|check| {
            check.key == key
                && check.overlapped
                && check
                    .overlap_cause
                    .as_deref()
                    .is_some_and(|cause| cause.contains("detached plain worker"))
        })
    ));
    finish_registered_check(&turn, key, check, false);
    let observation = turn.finish();
    assert_eq!(
        observation["occurrence"]["source_change"]["detection"], "assumed_missing_baseline",
        "an earlier ACK survives, but an exposed check cannot supply the closing baseline"
    );
}

#[tokio::test]
async fn detached_plain_writer_between_open_and_post_only_fences_the_exposed_launch() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("plain-between");
    let writer = other_session_in_worktree(&turn);
    let mut first = open_check(&turn, "first");
    let plain_full = "node scripts/test-launcher.mjs full --input plain";
    let mut plain = turn.recorder();
    plain
        .command_started_in(
            "plain-full",
            plain_full,
            Some(plain_full),
            Some(&root(&turn).to_string_lossy()),
        )
        .unwrap();
    turn.wait_for_snapshots();
    let (run, directory, started) = register_plain_worker(&turn, &writer);
    // Explicit recovery won execution.lock before worker admission. Its
    // empty lock alone is no evidence of settlement.
    fs::write(directory.join("execution.lock"), b"").unwrap();
    turn.state.refresh_test_runs_with(&|_, _| false, &|_, _| {});
    let app = app_router(turn.state.clone());
    let root_key = engram_exact_path_key(&root(&turn));
    assert!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .other_plain_writer(&turn.session_id, &root_key)
            .is_some()
    );
    fs::write(
        directory.join("results.json"),
        json!({
            "runId":run,"state":"failed","started":started,"ended":test_run_timestamp(),
            "exitCode":1,"interrupted":true,"error":"interrupted before admission; no stage ran",
            "inputSelection":{"kind":"plain","reason":"explicit --input plain"},
            "preflight":[],"stages":[{"name":"focused","state":"unrun"}]
        })
        .to_string(),
    )
    .unwrap();
    turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});
    assert!(turn.record(|r| {
        r.engram
            .active_turn_checks
            .iter()
            .any(|c| c.key == "first" && c.overlapped)
    }));
    let mut fresh = open_check(&turn, "fresh");
    // With identical launchers still open, only the explicit RUN identifies
    // which invocation produced the new request.
    let (status, ambiguous) = first.post(&app, &turn).await;
    assert_eq!(status, StatusCode::CONFLICT, "{ambiguous}");
    assert!(ambiguous["error"].as_str().unwrap().contains("ambiguous"));
    let output = format!("RUN {}", test_run_display_path(&fresh.run_dir));
    turn.state.observe_test_command_artifact(
        &turn.session_id,
        &EngramObservationProvenance::Ambient,
        "fresh",
        COMMAND,
        &output,
        false,
    );
    let (status, accepted) = fresh.post(&app, &turn).await;
    assert_eq!(status, StatusCode::CREATED, "{accepted}");
    let (status, refusal) = first.post(&app, &turn).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    let message = refusal["error"].as_str().unwrap();
    assert!(message.contains("detached plain worker") && !message.contains("ambiguous"));
    for (key, check, text) in [
        ("first", &mut first, message.to_owned()),
        ("fresh", &mut fresh, output),
    ] {
        check
            .recorder
            .command_completed_with_exit(
                key,
                COMMAND,
                &text,
                CommandStatus::Error,
                EngramCommandExit::Code(1),
            )
            .unwrap();
    }
    // An explicit plain full launch with no RUN cannot be the source of
    // a new committed full request, even when both invocations are open.
    let mut full = open_committed_check(&turn, "fresh-full", COMMITTED_FULL);
    let (status, accepted) = full.post(&app, &turn).await;
    assert_eq!(status, StatusCode::CREATED, "{accepted}");
    for (key, recorder, command) in [
        ("plain-full", &mut plain, plain_full),
        ("fresh-full", &mut full.recorder, COMMITTED_FULL),
    ] {
        recorder
            .command_completed_with_exit(
                key,
                command,
                "",
                CommandStatus::Error,
                EngramCommandExit::Code(1),
            )
            .unwrap();
    }
    turn.wait_for_snapshots();
    turn.finish();
}

#[tokio::test]
async fn detached_plain_writer_survives_upgrade_before_first_scan() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = start_named("plain-upgrade");
    let writer = other_session_in_worktree(&turn);
    let (worker, dir, started) = register_plain_worker(&turn, &writer);
    let results = dir.join("results.json");
    fs::write(
        &results,
        json!({"runId":worker,"state":"running","started":started,"pid":4241,
            "stages":[{"name":"focused","state":"running"}]})
        .to_string(),
    )
    .unwrap();

    // Recreate the durable registration as written before writer tracking.
    let snapshot = || {
        serde_json::to_value(PersistedState::from_inner(
            &turn.state.inner.lock().unwrap(),
        ))
        .unwrap()
    };
    let mut legacy = snapshot();
    legacy["testRunRegistrations"][&worker]
        .as_object_mut()
        .unwrap()
        .remove("pendingPlainWriter")
        .unwrap();
    let restore = |image: Value| {
        let restored = serde_json::from_value::<PersistedState>(image)
            .unwrap()
            .into_inner()
            .unwrap();
        // Keep the new reader's live named claim, but use the boot index.
        turn.state.inner.lock().unwrap().test_run_registrations = restored.test_run_registrations;
    };
    let key = crate::test_run::plain_writer_root(&fs::canonicalize(root(&turn)).unwrap());
    let guarded = || {
        turn.state
            .inner
            .lock()
            .unwrap()
            .other_plain_writer(&turn.session_id, &key)
            .is_some()
    };
    let mut unlinked = legacy.clone();
    unlinked["testRunRegistrations"][&worker]["locatorIdentity"] = Value::Null;
    restore(unlinked);
    assert!(
        !guarded(),
        "a run directory cannot establish a registration link"
    );
    restore(legacy.clone());
    let app = app_router(turn.state.clone());
    let (run, directory) = detached_request(&turn, &dir, &FOCUSED_ARGV);
    let (status, body) = post_run(&app, &turn, &run, &directory).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("detached plain worker")
    );
    assert!(
        !turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(&run)
    );

    let request = dir.join("request.json");
    let original = fs::read(&request).unwrap();
    let mut terminal = json!({"runId":"test-foreign","state":"passed","started":started,
        "ended":test_run_timestamp(),"exitCode":0,
        "stages":[{"name":"focused","state":"passed","code":0,"cleanup":{"state":"reaped"}}]});
    fs::write(&results, terminal.to_string()).unwrap();
    restore(legacy.clone());
    assert!(guarded(), "a foreign terminal cannot release this run");

    // With no readable original request the registration still protects
    // this tree. A different request cannot establish a mode or a release.
    terminal["runId"] = json!(worker);
    fs::write(&results, terminal.to_string()).unwrap();
    let mut replacement: Value = serde_json::from_slice(&original).unwrap();
    replacement["input"] = json!("commit");
    fs::write(&request, replacement.to_string()).unwrap();
    restore(legacy.clone());
    assert!(guarded());
    let saved = dir.join("saved-request");
    fs::rename(&request, &saved).unwrap();
    restore(legacy.clone());
    assert!(guarded());
    restore(snapshot());
    assert!(guarded());
    fs::write(&request, &original).unwrap();
    turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});
    assert!(!guarded(), "restored evidence settles on the ordinary scan");
    let scanned = snapshot();

    // The same old image can also be opened after the worker finished
    // offline. A later restart must remember either release without files.
    restore(legacy);
    assert!(!guarded());
    let offline = snapshot();
    fs::rename(&request, dir.join("retired-request")).unwrap();
    fs::rename(&results, dir.join("retired-results")).unwrap();
    restore(scanned);
    assert!(!guarded());
    restore(offline);
    assert!(!guarded());
    let (fresh, directory) = detached_request(&turn, &dir, &FOCUSED_ARGV);
    let (status, body) = post_run(&app, &turn, &fresh, &directory).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(
        turn.state.inner.lock().unwrap().test_run_registrations[&fresh]
            .named_root
            .is_some()
    );
}

#[tokio::test]
async fn detached_plain_writer_survives_launcher_exit() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = prepare_named("plain-live");
    turn.transport
        .named_roots
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .work_session_read_reply = Some(Ok(json!({
        "project_id":"github.com/example/source-root", "session_id":turn.session_id,
        "work_session":true,"capabilities":["host_work_v1","verification_record_v1"]
    })));
    turn.begin("Run the checks.");
    let root = root(&turn);
    let writer = other_session_in_worktree(&turn);
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let session = inner.session_mut(&writer).unwrap();
        assert!(session.engram.work_binding.is_none());
        session.session.status = SessionStatus::Active;
    }
    turn.state.note_engram_session_worktree_off_lock(&writer);
    let mut earlier = turn.recorder();
    earlier
        .command_started_in(
            "earlier",
            COMMAND,
            Some(COMMAND),
            Some(&root.to_string_lossy()),
        )
        .unwrap();
    let mut launcher = SessionRecorder::new(turn.state.clone(), writer.clone());
    let line = "node scripts/test-launcher.mjs focused --input plain --detach --notify coordinator -- cargo test --lib";
    launcher
        .command_started_in("plain", line, Some(line), Some(&root.to_string_lossy()))
        .unwrap();
    assert!(turn.record(|r| {
        r.engram
            .active_turn_checks
            .iter()
            .any(|c| c.key == "earlier" && c.overlapped)
    }));
    earlier
        .command_completed_with_exit(
            "earlier",
            COMMAND,
            "",
            CommandStatus::Error,
            EngramCommandExit::Code(1),
        )
        .unwrap();
    turn.wait_for_snapshots();
    let (run, directory, started) = register_plain_worker(&turn, &writer);
    let locator = test_run_display_path(&directory);
    let writer_cause = |path: &FsPath| {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        engram_other_writer_cause(&inner, index, &engram_exact_path_key(path))
    };
    // Even before the first scan, the durable row must rebuild the writer index.
    let restored = load_state(turn.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(
        restored
            .other_plain_writer(&turn.session_id, &engram_exact_path_key(&root))
            .unwrap()
            .run_id,
        run
    );
    // The index receives already resolved canonical names. Distinct
    // worktrees may coexist with case-only differences on the same volume.
    let key = engram_exact_path_key(&root);
    let other_case = if key == key.to_lowercase() {
        key.to_uppercase()
    } else {
        key.to_lowercase()
    };
    assert!(
        restored
            .other_plain_writer(&turn.session_id, &other_case)
            .is_none()
    );
    let publish = |results: Value, expected| {
        fs::write(
            directory.join("results.json"),
            serde_json::to_vec(&results).unwrap(),
        )
        .unwrap();
        turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});
        let inner = turn.state.inner.lock().unwrap();
        let entry = inner.test_runs.entries.with_run_id(&run).next().unwrap();
        assert_eq!(entry.summary.state, expected);
        let registration = &inner.test_run_registrations[&run];
        assert!(registration.work_binding.is_none() && registration.verification_record.is_none());
    };
    publish(
        json!({"runId":run, "state":"running","started":started,"pid":std::process::id(),
        "heartbeat":{"at":test_run_timestamp(),"everyMs":60000},
        "stages":[{"name":"focused","state":"running"}]}),
        TestRunState::Running,
    );
    assert!(writer_cause(&root).is_some());
    launcher
        .command_completed_with_exit(
            "plain",
            line,
            &format!(
                "RUN {locator}\nSTARTED {locator}\npid={} completion=mailbox:coordinator",
                std::process::id()
            ),
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    assert!(writer_cause(&root).is_some_and(|cause| cause.contains(&run)));
    turn.state
        .inner
        .lock()
        .unwrap()
        .session_mut(&writer)
        .unwrap()
        .session
        .status = SessionStatus::Idle;
    assert!(writer_cause(&root).is_some());
    assert!(
        writer_cause(&turn.root).is_none(),
        "MAIN is disjoint from the linked worker"
    );

    let dispatches = || {
        turn.transport
            .requests()
            .iter()
            .filter(|r| r.request["operation"] == "verification_record")
            .count()
    };
    let app = app_router(turn.state.clone());
    for key in ["during", "ends-before-post"] {
        let check = open_check(&turn, key);
        assert!(turn.record(|r| r.engram.active_turn_checks.iter().any(|c| {
            c.key == key
                && c.overlap_cause
                    .as_ref()
                    .is_some_and(|cause| cause.contains(&run))
        })));
        if key == "ends-before-post" {
            publish(
                json!({"runId":run,"state":"failed","started":started,"ended":test_run_timestamp(),
                "exitCode":1,"stages":[{"name":"focused","state":"failed","code":1,
                "cleanup":{"state":"reaped","trigger":"command-exit","pids":[]}}]}),
                TestRunState::Failed,
            );
            assert!(writer_cause(&root).is_none());
        }
        let (status, body) = check.post(&app, &turn).await;
        let OpenCheck {
            mut recorder,
            run_id,
            ..
        } = check;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains("detached plain worker") && error.contains("new check"),
            "{error}"
        );
        assert!(
            !turn
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(&run_id)
        );
        recorder
            .command_completed_with_exit(
                key,
                COMMAND,
                error,
                CommandStatus::Error,
                EngramCommandExit::Code(1),
            )
            .unwrap();
        turn.wait_for_snapshots();
        turn.state.engram_verification_records_tick();
        assert_eq!(dispatches(), 0);
    }

    // The same command in a fresh invocation is eligible after settlement.
    registered_check(&turn, "fresh");
    turn.transport
        .responses
        .lock()
        .unwrap()
        .push_back(ScriptedEngramControlResponse::Reply(Ok(json!({
            "operation":"a".repeat(32),"producer":"a".repeat(32),"run_outcome":"passed",
            "verifications":[{"stage":"focused","record_id":"b".repeat(32)}]
        }))));
    turn.state.engram_verification_records_tick();
    assert_eq!(dispatches(), 1);
    {
        let inner = turn.state.inner.lock().unwrap();
        let rows = &inner.test_run_registrations;
        assert_eq!(rows.len(), 2);
        assert!(rows[&run].verification_record.is_none());
        assert!(
            rows.values()
                .any(|row| row.initiating_session_id == turn.session_id
                    && matches!(
                        row.verification_record,
                        Some(TestRunVerificationAck::Settled { .. })
                    ))
        );
    }
    turn.finish();
}
