// Test-only child of src/tests/test_run_registration.rs. Owns the witnesses
// that an ordinary committed-input run's registration takes its work binding
// from the one named source root the launching session currently holds for the
// run's worktree, with that claim's current held binding, and pins
// that root; that a stale session binding is never used for it; that such a
// run in another worktree stays unbound, but two matching names refuse; and
// that a staged-lane run keeps copying the session's binding; and that the
// input kind joins the registration identity only when a request names one;
// and that a held read refused by a store in repair is a typed 503 after which
// the unchanged request registers once, while any other refusal stays a 502.
// Uses the parent's run and registration fixtures. Does not own the
// named-root lifecycle (src/tests/engram_source_roots.rs), observed commands,
// or the fence-time refusal of a flipped input (src/tests/test_run_phase_trace.rs).
// New module.
use super::*;

/// A fixed launcher request. Its identity below is the launcher's own digest
/// of these fields (`requestIdentity` in scripts/test-run-registration.mjs),
/// computed before the input kind joined the identity.
fn pinned_request() -> Value {
    json!({
        "runId": "test-identity-pinned", "root": "/repo", "full": true,
        "stages": [{ "name": "rust-tests" }], "owner": "session-one",
        "started": "2026-10-30T10:00:00.000Z", "creatorPid": 42, "detached": true,
    })
}

const PINNED_IDENTITY: &str = "b1b3be35621e7556ced036653b7314d47d953d2a0307c5d8fd8cefa42aed2731";

#[test]
fn a_request_without_input_keeps_its_unchanged_identity() {
    let request = pinned_request();
    assert_eq!(
        test_run_registration_identity(&request).unwrap(),
        PINNED_IDENTITY
    );
    // The unchanged path, recomputed: the fourteen immutable fields, null
    // when absent, in key order.
    let fields = [
        "runId",
        "root",
        "stages",
        "notifyTo",
        "full",
        "scope",
        "detached",
        "creatorPid",
        "owner",
        "started",
        "requiredBinaryEnv",
        "prerequisiteFiles",
        "needsCargo",
        "liveEngram",
    ];
    let unchanged: BTreeMap<_, _> = fields
        .into_iter()
        .map(|name| (name, request.get(name).cloned().unwrap_or(Value::Null)))
        .collect();
    assert_eq!(
        sha256_hex(&serde_json::to_vec(&unchanged).unwrap()),
        PINNED_IDENTITY
    );
}

#[test]
fn a_committed_input_request_has_a_different_identity() {
    let mut committed = pinned_request();
    committed["input"] = json!("commit");
    let identity = test_run_registration_identity(&committed).unwrap();
    assert_ne!(identity, PINNED_IDENTITY);
    let mut other = pinned_request();
    other["input"] = json!("tree");
    assert_ne!(test_run_registration_identity(&other).unwrap(), identity);
    assert_ne!(
        test_run_registration_identity(&other).unwrap(),
        PINNED_IDENTITY
    );
}

fn engram_owner(fixture: &RunFixture) -> (String, EngramAuthorityStoreKey) {
    let session = owner(fixture);
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.join("tracker.db"),
        project_id: "canonical-project".to_owned(),
    };
    let mut inner = fixture.state.inner.lock().unwrap();
    let project = inner
        .projects
        .iter_mut()
        .find(|project| project.id == fixture.project_id)
        .unwrap();
    project.engram = Some(EngramProjectSettings {
        enabled: true,
        authority_store_key: Some(store.clone()),
        ..EngramProjectSettings::default()
    });
    (session, store)
}

fn claim(label: &str) -> EngramControlWorkBinding {
    EngramControlWorkBinding {
        root_execution_id: format!("{label}-root"),
        work_id: format!("{label}-work"),
        run_id: format!("{label}-run"),
        work_revision: 3,
        claim_id: format!("{label}-claim"),
        claim_fence: 2,
    }
}

/// The fixture's main worktree as a named-root entry spells it.
fn canonical_root(fixture: &RunFixture) -> PathBuf {
    fs::canonicalize(&fixture.root).unwrap()
}

fn common_dir_key(fixture: &RunFixture) -> String {
    engram_exact_path_key(&fs::canonicalize(fixture.root.join(".git")).unwrap())
}

/// `session`'s name of `root` for `binding`'s claim, with the work's naming
/// history holding that run's canonical proof that the root is bound.
pub(super) fn name_root(
    fixture: &RunFixture,
    store: &EngramAuthorityStoreKey,
    binding: &EngramControlWorkBinding,
    session: &str,
    root: &FsPath,
    generation: u64,
) -> EngramWorkSourceRoot {
    let entry = EngramWorkSourceRoot {
        store: store.clone(),
        work_id: binding.work_id.clone(),
        short_ref: format!("{}-ref", binding.work_id),
        claim_id: binding.claim_id.clone(),
        claim_fence: binding.claim_fence,
        root: root.to_string_lossy().into_owned(),
        common_dir_key: common_dir_key(fixture),
        named_by_session: session.to_owned(),
        named_at: "2026-10-30T00:00:00.000Z".to_owned(),
        generation,
    };
    let feed = json!({ "kind": "run_execution", "id": binding.run_id });
    let read: EngramNamedRootReadResponse = serde_json::from_value(json!({
        "project_id": store.project_id, "work_id": binding.work_id, "run_id": binding.run_id,
        "claim_id": binding.claim_id, "root_execution_id": binding.root_execution_id,
        "run": { "state": "claimed", "generation": 2 },
        "named_root": { "state": "bound", "workspace_id": entry.root,
                        "generation": generation, "named_at": "2026-10-30T00:00:00Z" },
        "latest_event": null,
        "read_cut": { "feed": feed, "position": 1 },
    }))
    .unwrap();
    let mut inner = fixture.state.inner.lock().unwrap();
    inner.engram_work_source_roots.push(entry.clone());
    inner
        .engram_work_naming_history
        .push(EngramWorkNamingHistory {
            store: store.clone(),
            work_id: binding.work_id.clone(),
            acknowledged_root_binding: None,
            revision: 1,
            known_generation: generation,
            epoch: 0,
            frontier: None,
            owner_version: 0,
            transition: None,
            unresolved_runs: Vec::new(),
            retired_runs: Vec::new(),
            proofs: vec![EngramAuthorityProof {
                binding: binding.clone(),
                read,
            }],
            recovery_reason: None,
            retirements: Vec::new(),
        });
    let bindings = inner
        .engram_work_naming_history
        .iter()
        .flat_map(|history| {
            history.proofs.iter().map(|proof| EngramHeldClaim {
                work_id: proof.binding.work_id.clone(),
                short_ref: "named-work".to_owned(),
                claim_id: proof.binding.claim_id.clone(),
                claim_fence: proof.binding.claim_fence,
                focused: false,
                control_binding: Some(proof.binding.clone()),
            })
        })
        .collect();
    let project = inner
        .projects
        .iter_mut()
        .find(|project| project.id == fixture.project_id)
        .unwrap();
    let mut settings =
        crate::tests::engram_host_adapter::real_fixture_engram_settings(&fixture.root);
    settings.authority_store_key = Some(store.clone());
    project.engram = Some(settings);
    drop(inner);
    let transport = ScriptedEngramControlTransport::new([]);
    transport.replace_held_claims([Ok(EngramHeldClaims {
        items: bindings,
        omitted: 0,
    })]);
    fixture.state.install_test_engram_transport(transport);
    entry
}

fn set_session_binding(
    fixture: &RunFixture,
    session: &str,
    binding: Option<EngramControlWorkBinding>,
) {
    let mut inner = fixture.state.inner.lock().unwrap();
    let index = inner.find_session_index(session).unwrap();
    inner.sessions[index].engram.work_binding = binding;
}

/// Registers `run_id`, an ordinary committed-input run when `committed`
/// (`"input": "commit"`), else a staged-lane run whose request names no input.
fn register_run(
    fixture: &RunFixture,
    session: &str,
    run_id: &str,
    committed: bool,
) -> TestRunRegistration {
    let directory = registered_run(fixture, session, run_id);
    if committed {
        let path = directory.join("request.json");
        let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        request["input"] = json!("commit");
        fs::write(&path, request.to_string()).unwrap();
    }
    fixture
        .state
        .register_test_run(session, registration_request(run_id, &directory))
        .unwrap();
    let inner = fixture.state.inner.lock().unwrap();
    inner
        .test_run_registrations
        .get(run_id)
        .cloned()
        .expect("the registration is recorded")
}

#[test]
fn a_committed_input_run_in_the_sessions_named_root_binds_its_claim_with_control_off() {
    let fixture = RunFixture::new("registration-named-root-binds");
    let (session, store) = engram_owner(&fixture);
    let binding = claim("named");
    let entry = name_root(
        &fixture,
        &store,
        &binding,
        &session,
        &canonical_root(&fixture),
        1,
    );
    // Turn-gated control OFF: the session itself holds no binding.
    set_session_binding(&fixture, &session, None);
    let registration = register_run(&fixture, &session, "test-named-root-binds", true);
    assert_eq!(registration.work_binding.as_ref(), Some(&binding));
    assert_eq!(
        registration.named_root,
        Some(TestRunNamedRoot {
            workspace_id: entry.root.clone(),
            generation: 1,
        })
    );
    assert_eq!(registration.authority_store.as_ref(), Some(&store));
    assert!(!registration.validated_unbound);
    assert_eq!(
        fixture
            .summary("test-named-root-binds")
            .registration
            .bound_work_ids,
        [binding.work_id.clone()]
    );

    // A registration persisted before the pinned root still loads, unpinned.
    let mut wire = serde_json::to_value(&registration).unwrap();
    assert_eq!(wire["namedRoot"]["workspaceId"], json!(entry.root));
    wire.as_object_mut().unwrap().remove("namedRoot");
    let older: TestRunRegistration = serde_json::from_value(wire).unwrap();
    assert_eq!(older.named_root, None);
    assert_eq!(older.work_binding, registration.work_binding);
}

fn register_plain(fixture: &RunFixture, writer: &str) -> &'static str {
    let worker = "test-plain-worker";
    let directory = write_run(
        &fixture.runs_dir(),
        worker,
        json!({
            "root": fixture.root, "owner": writer, "full": false, "detached": true,
            "started": "2026-10-14T01:00:00.000Z",
            "stages": [{"name":"focused","command":"cargo","args":["test"]}]
        }),
        None,
    );
    fixture
        .state
        .register_test_run(writer, registration_request(worker, &directory))
        .unwrap();

    worker
}

#[cfg(unix)]
#[test]
fn detached_plain_writer_preserves_literal_posix_backslash() {
    let fixture = RunFixture::new("plain-native-paths");
    let (reader, store) = engram_owner(&fixture);
    let writer = owner(&fixture);
    run_git_test_command(
        &fixture.root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "seed",
        ],
    );
    let linked = |name: &str| {
        let path = fixture.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        run_git_test_command(
            &fixture.root,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path.to_str().unwrap(),
                "HEAD",
            ],
        );
        fs::canonicalize(path).unwrap()
    };
    let literal = linked(r"a\b");
    let nested = linked("a/b");
    name_root(&fixture, &store, &claim("reader"), &reader, &nested, 1);
    let worker = "test-literal";
    let dir = write_run(
        &engram_git_run_directory(&literal).unwrap(),
        worker,
        json!({"root":literal,"owner":writer,"full":false,"detached":true,
            "started":"2026-10-14T01:00:00.000Z",
            "stages":[{"name":"focused","command":"cargo","args":["test"]}]}),
        None,
    );
    fixture
        .state
        .register_test_run(&writer, registration_request(worker, &dir))
        .unwrap();
    let next = "test-nested";
    let mut request = full_request(&nested, "2026-10-14T01:00:00.000Z");
    request["owner"] = json!(reader);
    request["input"] = json!("commit");
    let dir = write_run(
        &engram_git_run_directory(&nested).unwrap(),
        next,
        request,
        None,
    );
    fixture
        .state
        .register_test_run(&reader, registration_request(next, &dir))
        .unwrap();
    let inner = fixture.state.inner.lock().unwrap();
    assert!(inner.test_run_registrations[next].named_root.is_some());
    assert!(
        inner
            .other_plain_writer(&reader, literal.to_str().unwrap())
            .is_some()
    );
}

#[test]
fn detached_plain_writer_upgrade_excludes_other_launch_modes() {
    let fixture = RunFixture::new("plain-legacy-modes");
    let writer = owner(&fixture);
    let reader = owner(&fixture);
    let key = crate::test_run::plain_writer_root(&canonical_root(&fixture));
    let register = |id: &str, mode: Value| {
        let mut request = json!({"root":fixture.root, "owner":writer, "detached":true,
            "started":"2026-10-14T01:00:00.000Z", "full":false,
            "stages":[{"name":"focused","command":"cargo","args":["test"]}]});
        request
            .as_object_mut()
            .unwrap()
            .extend(mode.as_object().unwrap().clone());
        let dir = write_run(&fixture.runs_dir(), id, request, None);
        fixture
            .state
            .register_test_run(&writer, registration_request(id, &dir))
            .unwrap();
        dir.join("request.json")
    };
    let commit = register("test-old-commit", json!({"input":"commit"}));
    let scope = register("test-old-scope", json!({"scope":{"category":"unit"}}));
    let foreground = register("test-old-foreground", json!({"detached":false}));
    let mut image = serde_json::to_value(PersistedState::from_inner(
        &fixture.state.inner.lock().unwrap(),
    ))
    .unwrap();
    for row in image["testRunRegistrations"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        row.as_object_mut().unwrap().remove("pendingPlainWriter");
    }
    let boot = || {
        serde_json::from_value::<PersistedState>(image.clone())
            .unwrap()
            .into_inner()
            .unwrap()
    };
    fs::rename(&foreground, foreground.with_extension("saved")).unwrap();
    assert!(boot().other_plain_writer(&reader, &key).is_none());

    // Both detached modes become uncertain with missing requests, and
    // both must be excluded again even when no terminal exists.
    for path in [&commit, &scope] {
        fs::rename(path, path.with_extension("saved")).unwrap();
    }
    let restored = boot();
    assert!(restored.other_plain_writer(&reader, &key).is_some());
    assert!(
        restored
            .other_plain_writer(&reader, &format!("{key}/other"))
            .is_none()
    );
    fixture.state.inner.lock().unwrap().test_run_registrations = restored.test_run_registrations;
    for path in [&commit, &scope] {
        fs::rename(path.with_extension("saved"), path).unwrap();
    }
    // Leave the scoped result absent and make the committed one unreadable.
    // Neither invalidates the independent proof of the launch mode.
    fs::write(commit.with_file_name("results.json"), b"{").unwrap();
    fixture.refresh(&[]);
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .other_plain_writer(&reader, &key)
            .is_none()
    );
}

#[test]
fn detached_plain_writer_leaves_unbound_registration_available() {
    let fixture = RunFixture::new("plain-worker-unbound");
    let (reader, _) = engram_owner(&fixture);
    register_plain(&fixture, &owner(&fixture));
    let registration = register_run(&fixture, &reader, "test-unbound", true);
    assert!(registration.named_root.is_none() && registration.work_binding.is_none());
}

#[test]
fn detached_plain_writer_blocks_new_bound_posts_but_not_an_existing_ack() {
    let fixture = RunFixture::new("plain-worker-admission");
    let (reader, store) = engram_owner(&fixture);
    let writer = owner(&fixture);
    name_root(
        &fixture,
        &store,
        &claim("reader"),
        &reader,
        &canonical_root(&fixture),
        1,
    );
    let accepted = register_run(&fixture, &reader, "test-accepted", true);
    assert!(accepted.named_root.is_some());

    let worker = register_plain(&fixture, &writer);

    // No provider start for the new request. Admission itself must check live
    // writers, including the interval before the first artifact scan.
    let next = "test-new-bound";
    let mut request = full_request(&fixture.root, "2026-10-14T01:00:00.000Z");
    request["owner"] = json!(reader);
    request["input"] = json!("commit");
    let next_dir = write_run(&fixture.runs_dir(), next, request, None);
    let assert_blocked = || {
        let error = fixture
            .state
            .register_test_run(&reader, registration_request(next, &next_dir))
            .err()
            .expect("an unsettled worker must prevent new bound admission");
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(
            error.message.contains("detached plain worker"),
            "{}",
            error.message
        );
    };
    assert_blocked();
    assert!(
        fixture
            .state
            .register_test_run(
                &reader,
                registration_request(&accepted.run_id, &fixture.runs_dir().join(&accepted.run_id))
            )
            .unwrap()
            .registered
    );

    fixture.refresh(&[]);
    assert_eq!(fixture.summary(worker).state, TestRunState::Unknown);
    assert_blocked();
    // A terminal copied from another run cannot clear this worker.
    let mut foreign = passed_results();
    foreign["runId"] = json!("test-other");
    fs::write(
        fixture.runs_dir().join(worker).join("results.json"),
        foreign.to_string(),
    )
    .unwrap();
    fixture.refresh(&[]);
    assert_eq!(fixture.summary(worker).state, TestRunState::Passed);
    assert_blocked();

    // The command owner can disappear while a detached child still writes.
    // Even the right run's terminal failure cannot settle unresolved cleanup.
    let result_path = fixture.runs_dir().join(worker).join("results.json");
    // Recovery can interrupt a running command before onOwner was saved.
    let interrupted = json!({"runId":worker,"state":"failed","interrupted":true,
        "pid":4241,"exitCode":1,"ended":test_run_timestamp(),
        "stages":[{"name":"focused","state":"failed","interrupted":true,
                   "error":"interrupted: command outcome is unknown"}]});
    fs::write(&result_path, interrupted.to_string()).unwrap();
    fixture.refresh(&[]);
    assert_blocked();
    // A legacy probe may have left its owner request but no running entry.
    let probe_request = result_path.with_file_name("preflight-cargo.log.owner-request.json");
    fs::write(&probe_request, "{}").unwrap();
    let mut legacy = interrupted.clone();
    legacy["stages"][0] = json!({"name":"focused","state":"unrun"});
    fs::write(&result_path, legacy.to_string()).unwrap();
    fixture.refresh(&[]);
    assert_blocked();
    legacy["preflight"] = json!([{"name":"cargo","state":"failed","interrupted":true}]);
    fs::write(&result_path, legacy.to_string()).unwrap();
    fixture.refresh(&[]);
    assert_blocked();
    let mut failure = json!({
        "runId":worker, "state":"failed","exitCode":1,"ended":test_run_timestamp(),
        "stages":[{"name":"focused","state":"failed","processOwner":{"pid":4242},
                   "cleanup":{"state":"unresolved","trigger":"owner-failure","pids":[]}}]
    });
    fs::write(&result_path, failure.to_string()).unwrap();
    fixture.refresh(&[]);
    assert_eq!(fixture.summary(worker).state, TestRunState::Failed);
    assert_blocked();
    failure["stages"][0]
        .as_object_mut()
        .unwrap()
        .remove("cleanup");
    fs::write(&result_path, failure.to_string()).unwrap();
    fixture.refresh(&[]);
    assert_blocked();
    failure["preflight"] = json!([{"name":"cargo","state":"failed","interrupted":true,
        "cleanup":{"state":"reaped","trigger":"launcher-exit","pids":[4243],"ownership":"posix-process-group"}}]);
    failure["stages"][0]["cleanup"] = json!({"state":"reaped","trigger":"command-exit","pids":[]});
    fs::write(&result_path, failure.to_string()).unwrap();
    fixture.refresh(&[]);
    assert!(
        fixture
            .state
            .register_test_run(&reader, registration_request(next, &next_dir))
            .unwrap()
            .registered
    );
}

#[test]
fn a_committed_input_run_ignores_a_stale_session_binding_for_another_claim() {
    let fixture = RunFixture::new("registration-named-root-stale");
    let (session, store) = engram_owner(&fixture);
    let stale = claim("stale");
    set_session_binding(&fixture, &session, Some(stale.clone()));
    let named = claim("named");
    name_root(
        &fixture,
        &store,
        &named,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let registration = register_run(&fixture, &session, "test-stale-named", true);
    assert_eq!(registration.work_binding.as_ref(), Some(&named));
    assert_ne!(registration.work_binding.as_ref(), Some(&stale));
}

#[test]
fn a_committed_input_run_without_a_matching_named_root_stays_unbound() {
    let fixture = RunFixture::new("registration-named-root-unmatched");
    let (session, store) = engram_owner(&fixture);
    let binding = claim("elsewhere");
    // The session's own binding is never the fallback.
    set_session_binding(&fixture, &session, Some(binding.clone()));
    let unnamed = register_run(&fixture, &session, "test-committed-unnamed", true);
    assert_eq!(
        unnamed.work_binding, None,
        "no named root: unbound, not the session's claim"
    );
    assert_eq!(unnamed.named_root, None);
    assert!(!unnamed.validated_unbound);

    // A name for another worktree does not match. The launching session's
    // held read, not the original namer's label, decides a retained name.
    name_root(
        &fixture,
        &store,
        &binding,
        &session,
        &canonical_root(&fixture).join("elsewhere"),
        1,
    );
    let other = claim("other-session");
    name_root(
        &fixture,
        &store,
        &other,
        "another-session",
        &canonical_root(&fixture),
        2,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    transport.replace_held_claims([Ok(current_held_claim(&binding))]);
    fixture.state.install_test_engram_transport(transport);
    let id = "test-named-root-elsewhere";
    let directory = registered_run(&fixture, &session, id);
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["input"] = json!("commit");
    fs::write(path, request.to_string()).unwrap();
    fixture
        .state
        .register_test_run(&session, registration_request(id, &directory))
        .unwrap();
    let inner = fixture.state.inner.lock().unwrap();
    assert!(inner.test_run_registrations[id].work_binding.is_none());
    assert!(!inner.test_run_registrations[id].validated_unbound);
}

#[path = "test_run_registration_handoff.rs"]
mod handoff;

#[test]
fn a_committed_input_run_under_two_matching_named_roots_reports_both_names() {
    let fixture = RunFixture::new("registration-named-root-two");
    let (session, store) = engram_owner(&fixture);
    let first = claim("first");
    let second = claim("second");
    name_root(
        &fixture,
        &store,
        &first,
        &session,
        &canonical_root(&fixture),
        1,
    );
    name_root(
        &fixture,
        &store,
        &second,
        &session,
        &canonical_root(&fixture),
        2,
    );
    set_session_binding(&fixture, &session, Some(first.clone()));
    let id = "test-named-root-two";
    let directory = registered_run(&fixture, &session, id);
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["input"] = json!("commit");
    fs::write(path, request.to_string()).unwrap();
    let error = fixture
        .state
        .register_test_run(&session, registration_request(id, &directory))
        .err()
        .expect("focus cannot resolve two matching names");
    assert_eq!(error.status, StatusCode::CONFLICT);
    for reason in [
        "ambiguous",
        &first.work_id,
        &first.claim_id,
        "generation 1",
        &second.work_id,
        &second.claim_id,
        "generation 2",
        "Clear the earlier name",
    ] {
        assert!(error.message.contains(reason), "{}", error.message);
    }
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(id)
    );
}

#[test]
fn committed_registration_refuses_ambiguity_added_during_its_held_read() {
    let fixture = RunFixture::new("registration-ambiguity-during-read");
    let (session, store) = engram_owner(&fixture);
    let original = claim("original");
    name_root(
        &fixture,
        &store,
        &original,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let keys = test_run_worktree_keys(&fixture.root).unwrap();
    let clock = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .engram_budget_clock_snapshot();
    let mut diagnostics = TestRunRegistrationDiagnostics::new("fixture");
    let prepared = fixture
        .state
        .read_test_run_current_launcher_named_binding(
            &session,
            "test-ambiguity-race",
            Some(&keys),
            &clock,
            test_run_registration_deadline(&clock, std::time::Instant::now()),
            &mut diagnostics,
        )
        .unwrap();
    let second = claim("second");
    name_root(
        &fixture,
        &store,
        &second,
        &session,
        &canonical_root(&fixture),
        2,
    );
    let inner = fixture.state.inner.lock().unwrap();
    let error = prepared
        .resolve_locked(&inner, &session, Some(&store), Some(&keys))
        .unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error.message.contains("ambiguous named roots"),
        "{}",
        error.message
    );
    for identity in [
        &original.work_id,
        &original.claim_id,
        &second.work_id,
        &second.claim_id,
    ] {
        assert!(error.message.contains(identity), "{}", error.message);
    }
    assert!(
        !inner
            .test_run_registrations
            .contains_key("test-ambiguity-race")
    );
}

#[test]
fn registration_ambiguity_reason_is_bounded_and_keeps_the_remedy() {
    let fixture = RunFixture::new("registration-ambiguity-reason");
    let (session, store) = engram_owner(&fixture);
    name_root(
        &fixture,
        &store,
        &claim("first"),
        &session,
        &canonical_root(&fixture),
        1,
    );
    name_root(
        &fixture,
        &store,
        &claim("second"),
        &session,
        &canonical_root(&fixture),
        2,
    );
    let keys = test_run_worktree_keys(&fixture.root).unwrap();
    let mut inner = fixture.state.inner.lock().unwrap();
    for entry in &mut inner.engram_work_source_roots {
        entry.work_id = format!("work-{}", "x\n\u{1b}雪".repeat(1000));
        entry.claim_id = format!("claim-{}", "y\r\u{1b}雪".repeat(1000));
        entry.generation = u64::MAX;
    }
    let error = test_run_registration_named_binding(&inner, &session, Some(&store), Some(&keys))
        .unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.is_ascii());
    assert!(error.message.len() <= 384, "{}", error.message.len());
    assert!(!error.message.chars().any(char::is_control));
    assert_eq!(
        error
            .message
            .matches("generation 18446744073709551615")
            .count(),
        2
    );
    assert!(
        error
            .message
            .ends_with("Clear the earlier name or use separate worktrees.")
    );
}

#[test]
fn a_staged_lane_run_still_copies_the_session_binding_beside_a_named_root() {
    let fixture = RunFixture::new("registration-named-root-staged");
    let (session, store) = engram_owner(&fixture);
    let session_binding = claim("session");
    let named = claim("named");
    // A different claim's name for this very worktree changes nothing here.
    name_root(
        &fixture,
        &store,
        &named,
        &session,
        &canonical_root(&fixture),
        1,
    );
    set_session_binding(&fixture, &session, Some(session_binding.clone()));
    let registration = register_run(&fixture, &session, "test-staged-copies", false);
    assert_eq!(registration.work_binding.as_ref(), Some(&session_binding));
    assert_eq!(registration.named_root, None);
    assert_eq!(registration.authority_store.as_ref(), Some(&store));
    assert!(!registration.validated_unbound);
    assert!(
        serde_json::to_value(&registration)
            .unwrap()
            .get("namedRoot")
            .is_none(),
        "a staged-lane registration persists as before"
    );

    // With no session binding it stays unbound, the named root notwithstanding.
    set_session_binding(&fixture, &session, None);
    let unbound = register_run(&fixture, &session, "test-staged-unbound", false);
    assert_eq!(unbound.work_binding, None);
    assert_eq!(unbound.named_root, None);
}

fn current_held_claim(binding: &EngramControlWorkBinding) -> EngramHeldClaims {
    EngramHeldClaims {
        items: vec![EngramHeldClaim {
            work_id: binding.work_id.clone(),
            short_ref: "current-work".to_owned(),
            claim_id: binding.claim_id.clone(),
            claim_fence: binding.claim_fence,
            focused: true,
            control_binding: Some(binding.clone()),
        }],
        omitted: 0,
    }
}

#[test]
fn committed_registration_reads_the_revision_after_the_holder_revises() {
    let fixture = RunFixture::new("registration-current-revision");
    let (session, store) = engram_owner(&fixture);
    let original = claim("revised");
    name_root(
        &fixture,
        &store,
        &original,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());
    // The exact held claim has been revised, while its canonical naming
    // proof still carries the revision at which the root was named.
    let mut current = original.clone();
    current.work_revision += 1;
    let mut held = current_held_claim(&current);
    held.omitted = 1; // Omitted siblings do not invalidate the exact present row.
    transport.replace_held_claims([Ok(held)]);
    let registration = register_run(
        &fixture,
        &session,
        "test-revision-before-registration",
        true,
    );
    assert_eq!(registration.work_binding.as_ref(), Some(&current));
    assert_eq!(transport.held_claim_reads(), 1);

    // A later revise must not rewrite the already registered association.
    // Engram compares that frozen revision to its current item when the
    // verification record arrives, so the intervening revision stays stale.
    let mut after_registration = current.clone();
    after_registration.work_revision += 1;
    transport.replace_held_claims([Ok(current_held_claim(&after_registration))]);
    let saved = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .get("test-revision-before-registration")
        .unwrap()
        .clone();
    assert_eq!(saved.work_binding, registration.work_binding);
    assert_ne!(saved.work_binding.as_ref(), Some(&after_registration));
    let replay = register_run(
        &fixture,
        &session,
        "test-revision-before-registration",
        true,
    );
    assert_eq!(replay.work_binding, registration.work_binding);
    assert_eq!(
        transport.held_claim_reads(),
        1,
        "active replay never reads the current claim"
    );
    let next = register_run(&fixture, &session, "test-revision-next-registration", true);
    assert_eq!(next.work_binding.as_ref(), Some(&after_registration));
    assert_eq!(transport.held_claim_reads(), 2);

    // Restore a retained identity in the same installed shape used after
    // compaction. Replay must still pin the first association, without RPC.
    let id = registration.run_id.clone();
    let summary = fixture.summary(&id);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_registrations.remove(&id);
        assert!(
            !inner
                .test_runs
                .entries
                .iter()
                .any(|row| row.summary.run_id == id),
            "registration fallback does not populate the scanner's index"
        );
        inner.test_runs.compactions_durable.insert(id.clone());
        inner.test_run_compacted.insert(
            id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: Some(registration.request_identity.clone()),
                summary,
                registration: Some(registration.clone()),
                observations: Vec::new(),
                request_stamp: None,
                results_stamp: None,
                reason: "fixture retained identity".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
    }
    let directory = fixture.runs_dir().join(&id);
    fixture
        .state
        .register_test_run(&session, registration_request(&id, &directory))
        .unwrap();
    assert_eq!(
        transport.held_claim_reads(),
        2,
        "compacted replay never reads the current claim"
    );
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_compacted[&id]
            .registration
            .as_ref(),
        Some(&registration)
    );
}

#[test]
fn committed_registration_never_falls_back_to_an_unavailable_or_different_claim() {
    let fixture = RunFixture::new("registration-current-claim-refusal");
    let (session, store) = engram_owner(&fixture);
    let original = claim("held");
    name_root(
        &fixture,
        &store,
        &original,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());
    let mut unavailable = current_held_claim(&original);
    unavailable.items[0].control_binding = None;
    let mut successor = original.clone();
    successor.claim_id = "successor-claim".to_owned();
    let mut other_run = original.clone();
    other_run.run_id = "another-run".to_owned();
    let mut disagreement = current_held_claim(&original);
    disagreement.items[0].claim_fence += 1;
    let mut regressed = original.clone();
    regressed.work_revision -= 1;
    let mut old_fence = original.clone();
    old_fence.claim_fence -= 1;
    let mut recovered = original.clone();
    recovered.claim_fence += 1;
    let mut duplicate = current_held_claim(&original);
    duplicate.items.push(duplicate.items[0].clone());
    let omitted = EngramHeldClaims {
        items: Vec::new(),
        omitted: 1,
    };
    for (index, (held, status, message)) in [
        (
            Ok(unavailable),
            StatusCode::CONFLICT,
            "held association changed",
        ),
        (
            Ok(current_held_claim(&successor)),
            StatusCode::CONFLICT,
            "unavailable or ambiguous",
        ),
        (
            Ok(current_held_claim(&other_run)),
            StatusCode::CONFLICT,
            "held association changed",
        ),
        (
            Ok(disagreement),
            StatusCode::CONFLICT,
            "held association changed",
        ),
        (
            Ok(current_held_claim(&regressed)),
            StatusCode::CONFLICT,
            "held association changed",
        ),
        (
            Ok(current_held_claim(&old_fence)),
            StatusCode::CONFLICT,
            "held association changed",
        ),
        (
            Ok(current_held_claim(&recovered)),
            StatusCode::CONFLICT,
            "name the source root again",
        ),
        (
            Ok(duplicate),
            StatusCode::CONFLICT,
            "unavailable or ambiguous",
        ),
        (Ok(omitted), StatusCode::CONFLICT, "bounded held list"),
        (
            Err(EngramTransportError::protocol("fixture held read failed")),
            StatusCode::BAD_GATEWAY,
            "fixture held read failed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        transport.replace_held_claims([held]);
        let run_id = format!("test-refused-current-claim-{index}");
        let directory = registered_run(&fixture, &session, &run_id);
        let path = directory.join("request.json");
        let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        request["input"] = json!("commit");
        fs::write(path, request.to_string()).unwrap();
        let error = fixture
            .state
            .register_test_run(&session, registration_request(&run_id, &directory))
            .err()
            .expect("registration must refuse");
        assert_eq!(error.status, status, "case {index}: {}", error.message);
        assert!(
            error.message.contains(message),
            "case {index}: {}",
            error.message
        );
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(&run_id)
        );
    }
}

/// The error the CLI held-claim reader returns when Engram exits with its
/// JSON refusal `code` on stderr.
fn cli_refusal(code: &str) -> EngramTransportError {
    let stderr = serde_json::to_vec_pretty(&json!({
        "error": { "code": code, "message": "fixture refusal", "details": {} }
    }))
    .unwrap();
    decode_engram_cli_json(
        EngramCliOutput {
            success: false,
            exit: EngramCliExit::Code(1),
            status: "exit code: 1".to_owned(),
            stdout: Vec::new(),
            stderr,
        },
        ENGRAM_WORK_BINDING_READER_LABEL,
    )
    .unwrap_err()
}

#[test]
fn a_store_in_repair_refuses_with_a_typed_transient_code_and_the_unchanged_request_registers_once()
{
    let fixture = RunFixture::new("registration-store-transient");
    let (session, store) = engram_owner(&fixture);
    let binding = claim("transient");
    name_root(
        &fixture,
        &store,
        &binding,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());
    let run_id = "test-store-transient";
    let directory = registered_run(&fixture, &session, run_id);
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["input"] = json!("commit");
    fs::write(path, request.to_string()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for code in ["work_projection_invalid", "projection_repair_required"] {
        transport.replace_held_claims([Err(cli_refusal(code))]);
        let error = fixture
            .state
            .register_test_run(&session, registration_request(run_id, &directory))
            .err()
            .expect("a store in repair refuses the registration");
        assert_eq!(
            error.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{code}: {}",
            error.message
        );
        assert!(error.message.contains(code), "{}", error.message);
        let body: Value = serde_json::from_slice(
            &runtime
                .block_on(axum::body::to_bytes(
                    error.into_response().into_body(),
                    64 * 1024,
                ))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["code"], "engram_store_transient");
        let inner = fixture.state.inner.lock().unwrap();
        assert!(!inner.test_run_registrations.contains_key(run_id));
        assert!(!inner.test_runs.registered.contains(run_id));
    }

    // Once the store is ready, the same request registers, exactly once.
    transport.replace_held_claims([Ok(current_held_claim(&binding))]);
    fixture
        .state
        .register_test_run(&session, registration_request(run_id, &directory))
        .unwrap();
    let registration = fixture.state.inner.lock().unwrap().test_run_registrations[run_id].clone();
    assert_eq!(registration.work_binding.as_ref(), Some(&binding));
    let reads = transport.held_claim_reads();
    fixture
        .state
        .register_test_run(&session, registration_request(run_id, &directory))
        .unwrap();
    assert_eq!(
        transport.held_claim_reads(),
        reads,
        "a replay reads nothing again"
    );
    let inner = fixture.state.inner.lock().unwrap();
    assert_eq!(inner.test_run_registrations[run_id], registration);
    assert!(!inner.test_runs.registration_failures.contains(run_id));
}

#[test]
fn any_other_held_read_refusal_stays_a_named_bad_gateway() {
    let fixture = RunFixture::new("registration-store-permanent");
    let (session, store) = engram_owner(&fixture);
    let binding = claim("permanent");
    name_root(
        &fixture,
        &store,
        &binding,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());
    let mut abnormal = cli_refusal("work_projection_invalid");
    abnormal.refusal_code = None;
    for (index, (error, cause)) in [
        (cli_refusal("work_invalid"), "work_invalid"),
        (cli_refusal("store_corrupt"), "store_corrupt"),
        (abnormal, "Engram"),
        (
            EngramTransportError::protocol("fixture held read failed"),
            "fixture held read failed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        transport.replace_held_claims([Err(error)]);
        let run_id = format!("test-store-permanent-{index}");
        let directory = registered_run(&fixture, &session, &run_id);
        let path = directory.join("request.json");
        let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        request["input"] = json!("commit");
        fs::write(path, request.to_string()).unwrap();
        let error = fixture
            .state
            .register_test_run(&session, registration_request(&run_id, &directory))
            .err()
            .expect("registration must refuse");
        assert_eq!(
            error.status,
            StatusCode::BAD_GATEWAY,
            "case {index}: {}",
            error.message
        );
        assert_eq!(error.kind, None, "case {index}");
        assert!(
            error.message.contains("held-claim read"),
            "case {index}: {}",
            error.message
        );
        assert!(
            error.message.contains(cause),
            "case {index}: {}",
            error.message
        );
        assert!(
            !error.message.contains("in repair"),
            "case {index}: {}",
            error.message
        );
    }
}

#[test]
fn only_a_plain_code_from_an_ordinary_exit_is_kept_as_the_refusal_code() {
    let failed = |exit, stderr: &[u8]| {
        decode_engram_cli_json(
            EngramCliOutput {
                success: false,
                exit,
                status: "fixture".to_owned(),
                stdout: Vec::new(),
                stderr: stderr.to_vec(),
            },
            "fixture",
        )
        .unwrap_err()
    };
    let refused = failed(
        EngramCliExit::Code(1),
        br#"  {"error":{"code":"work_projection_invalid"}}  "#,
    );
    assert_eq!(
        refused.refusal_code.as_deref(),
        Some("work_projection_invalid")
    );
    assert_eq!(
        refused.code.as_deref(),
        Some("control_unavailable"),
        "the transport code is unchanged"
    );
    assert!(engram_store_transient(&refused));
    let ignored: [(EngramCliExit, &[u8]); 5] = [
        (
            EngramCliExit::Abnormal,
            br#"{"error":{"code":"work_projection_invalid"}}"#,
        ),
        (EngramCliExit::Code(1), b"database is locked"),
        (
            EngramCliExit::Code(1),
            br#"{"error":{"code":"Work Projection"}}"#,
        ),
        (
            EngramCliExit::Code(1),
            br#"{"error":"work_projection_invalid"}"#,
        ),
        (
            EngramCliExit::Code(1),
            br#"{"code":"work_projection_invalid"}"#,
        ),
    ];
    for (exit, stderr) in ignored {
        let error = failed(exit, stderr);
        assert_eq!(
            error.refusal_code,
            None,
            "{}",
            String::from_utf8_lossy(stderr)
        );
        assert!(!engram_store_transient(&error));
    }
    // A control-transport reply carries Engram's code as its remote code.
    let remote = |code: &str| {
        EngramTransportError::remote(EngramControlErrorBody {
            code: code.to_owned(),
            message: "fixture".to_owned(),
        })
    };
    assert!(engram_store_transient(&remote(
        "projection_repair_required"
    )));
    assert!(!engram_store_transient(&remote("work_invalid")));
    assert!(!engram_store_transient(&EngramTransportError::transport(
        "work_projection_invalid"
    )));
}

#[test]
fn committed_registration_keeps_its_named_claim_if_the_model_changes_during_the_read() {
    let fixture = RunFixture::new("registration-model-rotation");
    let (session, store) = engram_owner(&fixture);
    let binding = claim("held-model-rotation");
    name_root(
        &fixture,
        &store,
        &binding,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    transport.replace_held_claims([Ok(current_held_claim(&binding))]);
    let state = fixture.state.clone();
    let owner = session.clone();
    transport.on_next_held_claim_read(move |_| {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner).unwrap();
        inner.sessions[index].session.model = "model-after-claim-read".into();
        inner.sessions[index].runtime_reset_required = true;
    });
    fixture.state.install_test_engram_transport(transport);
    let registration = register_run(&fixture, &session, "test-rotation-registered", true);
    assert_eq!(registration.work_binding, Some(binding));
    assert_eq!(registration.authority_store, Some(store));
    assert_eq!(registration.named_root.unwrap().generation, 1);
}

#[test]
fn committed_registration_rechecks_the_named_root_after_the_held_read() {
    for fence_only in [false, true] {
        let fixture = RunFixture::new("registration-root-change-during-read");
        let (session, store) = engram_owner(&fixture);
        let original = claim("root-race");
        name_root(
            &fixture,
            &store,
            &original,
            &session,
            &canonical_root(&fixture),
            1,
        );
        let keys = test_run_worktree_keys(&fixture.root).unwrap();
        let clock = fixture
            .state
            .inner
            .lock()
            .unwrap()
            .engram_budget_clock_snapshot();
        let mut diagnostics = TestRunRegistrationDiagnostics::new("fixture");
        let prepared = fixture
            .state
            .read_test_run_current_launcher_named_binding(
                &session,
                "test-root-race",
                Some(&keys),
                &clock,
                test_run_registration_deadline(&clock, std::time::Instant::now()),
                &mut diagnostics,
            )
            .unwrap();
        let mut inner = fixture.state.inner.lock().unwrap();
        if fence_only {
            inner.engram_work_source_roots[0].claim_fence += 1;
        } else {
            inner.engram_work_source_roots[0].generation += 1;
        }
        let error = prepared
            .resolve_locked(&inner, &session, Some(&store), Some(&keys))
            .unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(
            error.message,
            "test run named root changed during its claim read"
        );
    }
}

#[test]
fn an_expired_held_read_cannot_publish_a_late_registration() {
    for expiry in ["rpc", "rpc-error", "capture"] {
        let fixture = RunFixture::new("registration-held-read-budget");
        let (session, store) = engram_owner(&fixture);
        let binding = claim("budget");
        name_root(
            &fixture,
            &store,
            &binding,
            &session,
            &canonical_root(&fixture),
            1,
        );
        let clock = fixture.state.select_test_scripted_engram_budget_clock();
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .projects
            .iter_mut()
            .find(|project| project.id == fixture.project_id)
            .unwrap()
            .engram
            .as_mut()
            .unwrap()
            .deadline_ms = Some(20_000);
        let transport = ScriptedEngramControlTransport::new([]);
        let held = if expiry == "rpc-error" {
            Err(EngramTransportError::protocol("expired read error"))
        } else {
            Ok(current_held_claim(&binding))
        };
        transport.replace_held_claims([held]);
        let state = fixture.state.clone();
        transport.on_next_held_claim_read(move |timeout| {
            assert!(
                state.inner.try_lock_now().is_some(),
                "held RPC must run outside StateInner"
            );
            assert_eq!(
                timeout, TEST_RUN_REGISTRATION_DURABILITY_BUDGET,
                "the CLI shares the registration budget"
            );
            if expiry == "capture" {
                clock.advance(TEST_RUN_REGISTRATION_DURABILITY_BUDGET - Duration::from_secs(1));
                TEST_TEST_RUN_REGISTRATION_NEXT_LOCK.with(|slot| {
                    *slot.borrow_mut() =
                        Some(Box::new(move || clock.advance(Duration::from_secs(1))));
                });
            } else {
                clock.advance(TEST_RUN_REGISTRATION_DURABILITY_BUDGET);
            }
        });
        fixture
            .state
            .install_test_engram_transport(transport.clone());
        let id = "test-held-read-deadline";
        let directory = registered_run(&fixture, &session, id);
        let path = directory.join("request.json");
        let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        request["input"] = json!("commit");
        fs::write(path, request.to_string()).unwrap();
        let error = fixture
            .state
            .register_test_run(&session, registration_request(id, &directory))
            .err()
            .expect("expired registration must refuse");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            error.message.contains("budget expired before publication"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("category=deadline"),
            "{}",
            error.message
        );
        assert_eq!(transport.held_claim_reads(), 1);
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(id)
        );
    }
}

#[test]
fn committed_registration_rechecks_service_adapter_and_runtime_after_the_held_read() {
    for case in ["service", "adapter", "runtime"] {
        let fixture = RunFixture::new(&format!("registration-authority-race-{case}"));
        let (session, store) = engram_owner(&fixture);
        let binding = claim(case);
        name_root(
            &fixture,
            &store,
            &binding,
            &session,
            &canonical_root(&fixture),
            1,
        );
        let transport = ScriptedEngramControlTransport::new([]);
        transport.replace_held_claims([Ok(current_held_claim(&binding))]);
        let state = fixture.state.clone();
        let project = fixture.project_id.clone();
        let caller = session.clone();
        transport.on_next_held_claim_read(move |_| {
            if case == "adapter" {
                state.install_test_engram_transport(ScriptedEngramControlTransport::new([]));
            } else {
                let mut inner = state.inner.lock().unwrap();
                if case == "service" {
                    inner
                        .projects
                        .iter_mut()
                        .find(|row| row.id == project)
                        .unwrap()
                        .engram
                        .as_mut()
                        .unwrap()
                        .deadline_ms = Some(251);
                } else {
                    let index = inner.find_session_index(&caller).unwrap();
                    let (runtime, _commands) =
                        test_codex_runtime_handle("changed-during-held-read");
                    inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
                }
            }
        });
        fixture.state.install_test_engram_transport(transport);
        let id = "test-authority-race";
        let directory = registered_run(&fixture, &session, id);
        let path = directory.join("request.json");
        let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        request["input"] = json!("commit");
        fs::write(path, request.to_string()).unwrap();
        let error = fixture
            .state
            .register_test_run(&session, registration_request(id, &directory))
            .err()
            .expect("changed authority must refuse");
        assert_eq!(
            error.status,
            StatusCode::CONFLICT,
            "{case}: {}",
            error.message
        );
        assert_eq!(
            error.message.split(';').next(),
            Some("test run work authority changed during its read"),
            "{case}"
        );
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(id)
        );
    }
}

#[test]
fn an_unbound_committed_run_keeps_its_store_with_an_unavailable_inventory() {
    let fixture = RunFixture::new("registration-unbound-inventory");
    let (session, store) = engram_owner(&fixture);
    fixture
        .state
        .set_delegation_inventory_for_test(DelegationInventoryState::Failed { reason: "fixture" });
    let registration = register_run(&fixture, &session, "test-unbound-inventory", true);
    assert_eq!(registration.authority_store, Some(store));
    assert_eq!(registration.work_binding, None);
}

#[test]
fn concurrent_first_registrations_keep_the_first_inserted_association() {
    let fixture = RunFixture::new("registration-concurrent-claim");
    let (session, store) = engram_owner(&fixture);
    let original = claim("concurrent");
    name_root(
        &fixture,
        &store,
        &original,
        &session,
        &canonical_root(&fixture),
        1,
    );
    fixture.state.select_test_scripted_engram_budget_clock();
    let id = "test-concurrent-first-registration";
    let directory = registered_run(&fixture, &session, id);
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["input"] = json!("commit");
    fs::write(path, request.to_string()).unwrap();
    let transport = ScriptedEngramControlTransport::new([]);
    let mut first = original.clone();
    first.work_revision += 1;
    let mut second = first.clone();
    second.work_revision += 1;
    // The hook admits the competing POST before the original read returns.
    // Its held read consumes the first answer, then the original gets N+2.
    transport.replace_held_claims([
        Ok(current_held_claim(&first)),
        Ok(current_held_claim(&second)),
    ]);
    let state = fixture.state.clone();
    let caller = session.clone();
    let competing_directory = directory.clone();
    transport.on_next_held_claim_read(move |_| {
        state
            .register_test_run(&caller, registration_request(id, &competing_directory))
            .unwrap();
    });
    fixture
        .state
        .install_test_engram_transport(transport.clone());
    fixture
        .state
        .register_test_run(&session, registration_request(id, &directory))
        .unwrap();
    assert_eq!(transport.held_claim_reads(), 2);
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_registrations[id]
            .work_binding
            .as_ref(),
        Some(&first)
    );
    fixture
        .state
        .register_test_run(&session, registration_request(id, &directory))
        .unwrap();
    assert_eq!(
        transport.held_claim_reads(),
        2,
        "the subsequent replay reads neither association again"
    );
}

#[test]
fn staged_and_unbound_runs_keep_their_existing_capture_deadline_behavior() {
    for committed in [false, true] {
        let fixture = RunFixture::new("registration-no-claim-read-deadline");
        let session = owner(&fixture);
        let clock = fixture.state.select_test_scripted_engram_budget_clock();
        TEST_TEST_RUN_REGISTRATION_NEXT_LOCK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                // The first diagnostic lock resolves the project. The next
                // is capture; no new production clock lock intervenes.
                TEST_TEST_RUN_REGISTRATION_NEXT_LOCK.with(|next| {
                    *next.borrow_mut() = Some(Box::new(move || {
                        clock.advance(TEST_RUN_REGISTRATION_DURABILITY_BUDGET)
                    }));
                });
            }));
        });
        let saved = register_run(&fixture, &session, "test-no-held-read-deadline", committed);
        assert_eq!(saved.work_binding, None);
        assert_eq!(saved.named_root, None);
    }
}

#[test]
fn committed_registration_determines_sole_held_claim_when_earlier_own_name_is_proven_unheld() {
    let fixture = RunFixture::new("registration-unheld-own-sibling");
    let (session, store) = engram_owner(&fixture);
    let first = claim("first-ended");
    let second = claim("second-live");
    name_root(
        &fixture,
        &store,
        &first,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let second_entry = name_root(
        &fixture,
        &store,
        &second,
        &session,
        &canonical_root(&fixture),
        2,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());

    // Complete held list proving `first` is no longer held by `session` (e.g.,
    // handed off, completed or released) deterministically selects `second`.
    transport.replace_held_claims([Ok(current_held_claim(&second))]);
    let registered = register_run(&fixture, &session, "test-unheld-own-resolves", true);
    assert_eq!(registered.work_binding.as_ref(), Some(&second));
    assert_eq!(
        registered.named_root,
        Some(TestRunNamedRoot {
            workspace_id: second_entry.root.clone(),
            generation: 2,
        })
    );

    // Negative control 1: truncated held list (`omitted > 0`) cannot prove
    // `first` is unheld, so registration refuses without guessing and does not
    // falsely claim the earlier unverified entry is clearable.
    let mut omitted_held = current_held_claim(&second);
    omitted_held.omitted = 1;
    transport.replace_held_claims([Ok(omitted_held)]);
    let omitted_id = "test-omitted-own-refuses";
    let omitted_dir = registered_run(&fixture, &session, omitted_id);
    let omitted_req_path = omitted_dir.join("request.json");
    let mut omitted_req: Value =
        serde_json::from_slice(&fs::read(&omitted_req_path).unwrap()).unwrap();
    omitted_req["input"] = json!("commit");
    fs::write(&omitted_req_path, omitted_req.to_string()).unwrap();
    let error = fixture
        .state
        .register_test_run(&session, registration_request(omitted_id, &omitted_dir))
        .err()
        .expect("truncated held list must not guess");
    assert_eq!(error.status, StatusCode::CONFLICT);
    let core_reason = error.message.split("; phase=").next().unwrap();
    assert!(
        core_reason.contains("ambiguous named roots"),
        "{core_reason}"
    );
    assert!(
        !core_reason.contains("Clear the earlier name"),
        "must not promise clearing an entry not confirmed clearable: {core_reason}"
    );
    assert!(core_reason.len() <= 384, "{}", core_reason.len());
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(omitted_id)
    );

    // Negative control 2: both claims held, earlier claim has no active control
    // binding (pending handoff offer) -> refuses as ambiguous and does not
    // offer `"Clear the earlier name"`.
    let pending_handoff_held = EngramHeldClaims {
        items: vec![
            EngramHeldClaim {
                work_id: first.work_id.clone(),
                short_ref: "first-work".to_owned(),
                claim_id: first.claim_id.clone(),
                claim_fence: first.claim_fence,
                focused: false,
                control_binding: None,
            },
            current_held_claim(&second).items.remove(0),
        ],
        omitted: 0,
    };
    transport.replace_held_claims([Ok(pending_handoff_held)]);
    let handoff_id = "test-pending-handoff-ambiguous";
    let handoff_dir = registered_run(&fixture, &session, handoff_id);
    let handoff_req_path = handoff_dir.join("request.json");
    let mut handoff_req: Value =
        serde_json::from_slice(&fs::read(&handoff_req_path).unwrap()).unwrap();
    handoff_req["input"] = json!("commit");
    fs::write(&handoff_req_path, handoff_req.to_string()).unwrap();
    let error = fixture
        .state
        .register_test_run(&session, registration_request(handoff_id, &handoff_dir))
        .err()
        .expect("two held claims must refuse even if one lacks control binding");
    assert_eq!(error.status, StatusCode::CONFLICT);
    let core_reason = error.message.split("; phase=").next().unwrap();
    assert!(
        core_reason.contains("ambiguous named roots")
            && core_reason.contains(&first.work_id)
            && core_reason.contains(&second.work_id)
            && !core_reason.contains("Clear the earlier name"),
        "{core_reason}"
    );
    assert!(core_reason.len() <= 384, "{}", core_reason.len());

    // Negative control 3: neither own-named claim is held -> refuses and points
    // to releasing ended names rather than claiming clearing is unavailable.
    transport.replace_held_claims([Ok(EngramHeldClaims {
        items: Vec::new(),
        omitted: 0,
    })]);
    let none_id = "test-both-unheld-own-refuses";
    let none_dir = registered_run(&fixture, &session, none_id);
    let none_req_path = none_dir.join("request.json");
    let mut none_req: Value = serde_json::from_slice(&fs::read(&none_req_path).unwrap()).unwrap();
    none_req["input"] = json!("commit");
    fs::write(&none_req_path, none_req.to_string()).unwrap();
    let error = fixture
        .state
        .register_test_run(&session, registration_request(none_id, &none_dir))
        .err()
        .expect("two unheld own names must refuse");
    assert_eq!(error.status, StatusCode::CONFLICT);
    let core_reason = error.message.split("; phase=").next().unwrap();
    assert!(
        core_reason.ends_with(
            "Release ended names (termal_release_named_root) or use separate worktrees."
        ),
        "{core_reason}"
    );
    assert!(core_reason.len() <= 384, "{}", core_reason.len());
}

#[test]
fn committed_registration_determines_adopted_handoff_claim_beside_unheld_own_name() {
    let fixture = RunFixture::new("registration-adopted-beside-unheld-own");
    let (session, store) = engram_owner(&fixture);
    let own_old = claim("own-old");
    let adopted = claim("adopted-live");
    name_root(
        &fixture,
        &store,
        &own_old,
        &session,
        &canonical_root(&fixture),
        1,
    );
    let adopted_entry = name_root(
        &fixture,
        &store,
        &adopted,
        "another-session",
        &canonical_root(&fixture),
        2,
    );
    let transport = ScriptedEngramControlTransport::new([]);
    fixture
        .state
        .install_test_engram_transport(transport.clone());

    // Complete held list shows `session` holds only `adopted`, not `own_old`.
    transport.replace_held_claims([Ok(current_held_claim(&adopted))]);
    let registered = register_run(&fixture, &session, "test-adopted-resolves", true);
    assert_eq!(registered.work_binding.as_ref(), Some(&adopted));
    assert_eq!(
        registered.named_root,
        Some(TestRunNamedRoot {
            workspace_id: adopted_entry.root.clone(),
            generation: 2,
        })
    );

    // Negative control: when `session` holds BOTH `own_old` and `adopted`,
    // registration refuses as ambiguous and credits neither.
    let mut both_held = current_held_claim(&own_old);
    both_held.items.extend(current_held_claim(&adopted).items);
    transport.replace_held_claims([Ok(both_held)]);
    let both_id = "test-own-and-adopted-ambiguous";
    let both_dir = registered_run(&fixture, &session, both_id);
    let both_req_path = both_dir.join("request.json");
    let mut both_req: Value = serde_json::from_slice(&fs::read(&both_req_path).unwrap()).unwrap();
    both_req["input"] = json!("commit");
    fs::write(&both_req_path, both_req.to_string()).unwrap();
    let error = fixture
        .state
        .register_test_run(&session, registration_request(both_id, &both_dir))
        .err()
        .expect("holding both own and adopted claims on one worktree must refuse");
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error.message.contains("ambiguous named roots")
            && error.message.contains(&own_old.work_id)
            && error.message.contains(&adopted.work_id),
        "{}",
        error.message
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(both_id)
    );

    // Negative control 2: when `session` holds its own `own_old` (active
    // binding) AND inherited `adopted` whose `control_binding` is null (e.g.,
    // pending handoff offer), registration must still refuse as ambiguous and
    // never credit `own_old`.
    let mut adopted_null = current_held_claim(&adopted).items.remove(0);
    adopted_null.control_binding = None;
    let mut held_with_null_inherited = current_held_claim(&own_old);
    held_with_null_inherited.items.push(adopted_null);
    transport.replace_held_claims([Ok(held_with_null_inherited)]);
    let null_id = "test-inherited-null-binding-ambiguous";
    let null_dir = registered_run(&fixture, &session, null_id);
    let null_req_path = null_dir.join("request.json");
    let mut null_req: Value = serde_json::from_slice(&fs::read(&null_req_path).unwrap()).unwrap();
    null_req["input"] = json!("commit");
    fs::write(&null_req_path, null_req.to_string()).unwrap();
    let error = fixture
        .state
        .register_test_run(&session, registration_request(null_id, &null_dir))
        .err()
        .expect("inherited held claim with null binding must still refuse ambiguity");
    assert_eq!(error.status, StatusCode::CONFLICT);
    let core_reason = error.message.split("; phase=").next().unwrap();
    assert!(
        core_reason.contains("ambiguous named roots")
            && core_reason.contains(&own_old.work_id)
            && core_reason.contains(&adopted.work_id)
            && !core_reason.contains("Clear the earlier name"),
        "{core_reason}"
    );
    assert!(core_reason.len() <= 384, "{}", core_reason.len());
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(null_id)
    );

    // Negative control 3: truncated held list (`omitted > 0`) omitting the
    // foreign retained root names both known roots and an applicable remedy.
    let mut omitted_foreign = current_held_claim(&own_old);
    omitted_foreign.omitted = 1;
    transport.replace_held_claims([Ok(omitted_foreign)]);
    let omitted_id = "test-omitted-foreign-identities";
    let omitted_dir = registered_run(&fixture, &session, omitted_id);
    let omitted_req_path = omitted_dir.join("request.json");
    let mut omitted_req: Value =
        serde_json::from_slice(&fs::read(&omitted_req_path).unwrap()).unwrap();
    omitted_req["input"] = json!("commit");
    fs::write(&omitted_req_path, omitted_req.to_string()).unwrap();
    let error = fixture
        .state
        .register_test_run(&session, registration_request(omitted_id, &omitted_dir))
        .err()
        .expect("truncated held list omitting foreign sibling must refuse");
    assert_eq!(error.status, StatusCode::CONFLICT);
    let core_reason = error.message.split("; phase=").next().unwrap();
    for expected in [
        "candidate ownership is absent from the bounded held list",
        &adopted.work_id,
        &adopted.claim_id,
        &own_old.work_id,
        &own_old.claim_id,
        "Use separate worktrees or retry with a complete held list.",
    ] {
        assert!(
            core_reason.contains(expected),
            "missing `{expected}` in {core_reason}"
        );
    }
    assert!(core_reason.len() <= 384, "{}", core_reason.len());
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(omitted_id)
    );
}
