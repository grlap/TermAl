// Host registration owns pin validation and durable replay. Scripted process
// output exercises that boundary without executing a fixture or a live store.
use super::*;
use crate::tests::engram_source_owner::{source_owner_fixture_binary, source_owner_reply};

fn configured_owner(fixture: &RunFixture) {
    let binary = source_owner_fixture_binary(&fixture.root);
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .projects
        .iter_mut()
        .find(|project| project.id == fixture.project_id)
        .unwrap()
        .engram = Some(EngramProjectSettings {
        binary_path: Some(binary.to_str().unwrap().into()),
        ..EngramProjectSettings::default()
    });
}

fn observed_owner(
    state: &AppState,
    session: &str,
    deadline: std::time::Instant,
) -> Result<(EngramSourceOwnerPin, EngramSourceOwnerAuthority), ApiError> {
    state.source_owner_metadata_snapshot_with(session, deadline, |_, _, args, _, _| {
        Ok(source_owner_reply(args))
    })
}

fn pinned_run(
    fixture: &RunFixture,
    session: &str,
    id: &str,
    pin: &EngramSourceOwnerPin,
) -> PathBuf {
    let directory = registered_run(fixture, session, id);
    let path = directory.join("request.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["sourceOwner"] = serde_json::to_value(pin).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    directory
}

// A native registration persisted both endpoint observations on the same row.
// Start with the current selectors, then restore the older wire data from disk.
fn add_native_endpoints(row: &mut Value) {
    let source = json!({
        "root": row["worktree"], "measured_at": row["registeredAt"],
        "source_owner": row["sourceOwner"],
        "source_id": {"commit": "1".repeat(40), "tree": "2".repeat(40), "changes": [], "submodules": []}
    });
    row["declaredNative"] = json!({
        "host_instance": "host", "execution_id": "exec", "session_id": row["owningSessionId"],
        "run_id": row["runId"], "run_directory": row["runDirectory"], "common_dir": ".git",
        "request_identity": row["requestIdentity"], "registered_at": row["registeredAt"],
        "source": source, "provider_time": {},
        "declaration": {
            "root": row["worktree"], "entry": {"command": "dotnet test", "cwd": ".", "artifact": "test.trx"},
            "declaration_sha256": "3".repeat(64), "declaration_bytes": 70, "artifact_start": "Absent",
            "artifact_canonical": "test.trx", "started": std::time::UNIX_EPOCH
        },
        "store": {"databasePath": "engram.db", "projectId": "fixture"},
        "binding": {"root_execution_id": "exec", "work_id": "work", "run_id": "run",
                    "work_revision": 1, "claim_id": "claim", "claim_fence": 1},
        "named": {"workspaceId": "root", "generation": 1}
    });
    row["declaredTerminal"] = json!({
        "results_digest": "4".repeat(64), "source": source, "reported_success": true,
        "check": {"stage": "focused", "check_kind": "test", "command": "dotnet test",
                  "check_fingerprint": "5".repeat(64), "outcome": "passed"}
    });
}

#[test]
fn source_owner_registration_persists_verified_pin_and_replays_the_original_identity() {
    let _clock = SourceTestClock::frozen();
    let fixture = RunFixture::new("source-pin-reg");
    let session = owner(&fixture);
    configured_owner(&fixture);
    let (pin, _) = observed_owner(
        &fixture.state,
        &session,
        engram_source_now() + ENGRAM_SOURCE_COMMAND_BUDGET,
    )
    .unwrap();
    let id = "test-source-owner-pin";
    let directory = pinned_run(&fixture, &session, id, &pin);
    let path = directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["sourceOwner"]["sha256"] = json!("a".repeat(64));
    request["sourceOwner"]["binaryVersion"] = json!("previous release");
    fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
    for _ in 0..2 {
        let response = fixture
            .state
            .register_test_run_inner_with_source_owner(
                &session,
                registration_request(id, &directory),
                &mut TestRunRegistrationDiagnostics::new(&fixture.state.server_instance_id),
                observed_owner,
            )
            .unwrap();
        assert!(response.registered);
        assert_eq!(
            fixture.state.inner.lock().unwrap().test_run_registrations[id].source_owner_selection(),
            Some(pin.selection())
        );
    }
    let loaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let loaded_row = &loaded.test_run_registrations[id];
    let mut raw = serde_json::to_value(loaded_row).unwrap();
    assert_eq!(raw["sourceOwner"], serde_json::to_value(&pin).unwrap());
    add_native_endpoints(&mut raw);
    let current_native: TestRunRegistration = serde_json::from_value(raw.clone()).unwrap();

    // Restore a database row written before the two-field representation.
    // The old and new registrations have the same original immutable request.
    let history_path = fixture.root.join("historical.sqlite");
    rusqlite::Connection::open(fixture.state.persistence_path.as_path())
        .unwrap()
        .execute("VACUUM INTO ?1", [history_path.to_str().unwrap()])
        .unwrap();
    raw["sourceOwner"] = request["sourceOwner"].clone();
    for (endpoint, digit) in [("declaredNative", "b"), ("declaredTerminal", "c")] {
        let owner = &mut raw[endpoint]["source"]["source_owner"];
        owner["sha256"] = json!(digit.repeat(64));
        owner["binaryVersion"] = json!(format!("previous {endpoint} release"));
    }
    let history = rusqlite::Connection::open(&history_path).unwrap();
    assert_eq!(history.execute(
        "UPDATE state_metadata_units SET value_json=?1 WHERE field_name='testRunRegistrations' AND item_key=?2",
        rusqlite::params![raw.to_string(), format!("/{id}")],
    ).unwrap(), 1);
    drop(history);
    let mut historical = load_state(&history_path).unwrap().unwrap();
    let restored = &historical.test_run_registrations[id];
    assert!(restored.matches_registration_snapshot(&current_native));
    assert_eq!(restored.request_identity, loaded_row.request_identity);
    let interrupted_at = "2026-11-30T12:00:00.000Z";
    historical
        .test_run_registrations
        .update(id, |row| {
            row.monitoring_interrupted_at = Some(interrupted_at.to_owned())
        })
        .unwrap();
    persist_state(&history_path, &historical).unwrap();
    let rewritten = load_state(&history_path).unwrap().unwrap();
    assert_eq!(
        rewritten.test_run_registrations[id]
            .monitoring_interrupted_at
            .as_deref(),
        Some(interrupted_at)
    );
    let rewritten_row = serde_json::to_value(&rewritten.test_run_registrations[id]).unwrap();
    assert_eq!(rewritten_row["sourceOwner"], raw["sourceOwner"]);
    for endpoint in ["declaredNative", "declaredTerminal"] {
        assert_eq!(
            rewritten_row[endpoint]["source"], raw[endpoint]["source"],
            "{endpoint}"
        );
    }
    let live_before_replay = fixture.state.inner.lock().unwrap().test_run_registrations[id].clone();
    let original_bytes = fs::read(&pin.binary_path).unwrap();
    let mut upgraded = original_bytes.clone();
    upgraded.extend_from_slice(b"upgraded producer");
    fs::write(&pin.binary_path, upgraded).unwrap();
    let response = fixture
        .state
        .register_test_run_inner_with_source_owner(
            &session,
            registration_request(id, &directory),
            &mut TestRunRegistrationDiagnostics::new(&fixture.state.server_instance_id),
            observed_owner,
        )
        .unwrap();
    assert!(response.registered);
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_registrations[id],
        live_before_replay
    );
    fs::write(&pin.binary_path, original_bytes).unwrap();
    let path = directory.join("request.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("sourceOwner");
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    let error = fixture
        .state
        .register_test_run_inner_with_source_owner(
            &session,
            registration_request(id, &directory),
            &mut TestRunRegistrationDiagnostics::new(&fixture.state.server_instance_id),
            |_, _, _| panic!("a legacy request must not acquire a source owner"),
        )
        .err()
        .unwrap();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_registrations[id],
        live_before_replay
    );
}

#[test]
fn source_owner_registration_refuses_pin_mismatch_and_configuration_race_before_publication() {
    let _clock = SourceTestClock::frozen();
    let fixture = RunFixture::new("source-pin-race");
    let session = owner(&fixture);
    configured_owner(&fixture);
    let (pin, _) = observed_owner(
        &fixture.state,
        &session,
        engram_source_now() + ENGRAM_SOURCE_COMMAND_BUDGET,
    )
    .unwrap();
    let mut wrong = pin.clone();
    wrong.binary_path = fixture.root.join("other.exe").to_str().unwrap().into();
    let id = "test-source-owner-mismatch";
    let directory = pinned_run(&fixture, &session, id, &wrong);
    let error = fixture
        .state
        .register_test_run_inner_with_source_owner(
            &session,
            registration_request(id, &directory),
            &mut TestRunRegistrationDiagnostics::new(&fixture.state.server_instance_id),
            observed_owner,
        )
        .err()
        .unwrap();
    assert!(error.message.contains("pin does not match"), "{error:?}");
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(id)
    );
    let id = "test-source-owner-race";
    let directory = pinned_run(&fixture, &session, id, &pin);
    let error = fixture
        .state
        .register_test_run_inner_with_source_owner(
            &session,
            registration_request(id, &directory),
            &mut TestRunRegistrationDiagnostics::new(&fixture.state.server_instance_id),
            |state, session, deadline| {
                let observed = observed_owner(state, session, deadline)?;
                state
                    .inner
                    .lock()
                    .unwrap()
                    .projects
                    .iter_mut()
                    .find(|p| p.id == fixture.project_id)
                    .unwrap()
                    .engram
                    .as_mut()
                    .unwrap()
                    .binary_path = Some("changed".into());
                Ok(observed)
            },
        )
        .err()
        .unwrap();
    assert!(
        error
            .message
            .contains("configuration changed before publication"),
        "{error:?}"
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

/// Registration refuses a project with no Engram binaryPath exactly as before:
/// the same 409 and message, with no "code". The typed code is the
/// source-owner metadata GET's alone. Both registration paths meet it: the
/// owner check itself, and the re-check just before publication.
#[test]
fn source_owner_registration_refuses_an_unconfigured_project_without_a_code() {
    let _clock = SourceTestClock::frozen();
    let fixture = RunFixture::new("source-pin-unconfigured");
    let session = owner(&fixture);
    configured_owner(&fixture);
    let (pin, _) = observed_owner(
        &fixture.state,
        &session,
        engram_source_now() + ENGRAM_SOURCE_COMMAND_BUDGET,
    )
    .unwrap();
    let unconfigure = |state: &AppState| {
        state
            .inner
            .lock()
            .unwrap()
            .projects
            .iter_mut()
            .find(|p| p.id == fixture.project_id)
            .unwrap()
            .engram = None;
    };
    let wire = |error: ApiError| -> (StatusCode, Value) {
        let response = error.into_response();
        let status = response.status();
        let bytes = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(axum::body::to_bytes(response.into_body(), 8192))
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    };
    let mut refusals = Vec::new();
    for (case, before_check) in [("owner check", true), ("before publication", false)] {
        configured_owner(&fixture);
        let id = format!("test-source-owner-unconfigured-{}", before_check);
        let directory = pinned_run(&fixture, &session, &id, &pin);
        let error = fixture
            .state
            .register_test_run_inner_with_source_owner(
                &session,
                registration_request(&id, &directory),
                &mut TestRunRegistrationDiagnostics::new(&fixture.state.server_instance_id),
                |state, session, deadline| {
                    if before_check {
                        unconfigure(state);
                        return observed_owner(state, session, deadline);
                    }
                    let observed = observed_owner(state, session, deadline)?;
                    unconfigure(state);
                    Ok(observed)
                },
            )
            .err()
            .unwrap();
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .contains_key(&id),
            "{case}"
        );
        refusals.push((case, wire(error)));
    }
    for (case, (status, body)) in refusals {
        assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("binaryPath is not configured"),
            "{case}: {body}"
        );
        assert!(body.get("code").is_none(), "{case}: {body}");
    }
}

#[test]
fn source_owner_request_is_closed_and_only_present_pins_change_legacy_identity() {
    let root = TestTempRoot::create("source-pin-identity");
    let pin = EngramSourceOwnerPin {
        binary_path: root.join("engram.exe").to_str().unwrap().into(),
        source_version: 1,
    };
    let legacy = json!({"runId":"test-owner-identity", "root":root.to_str().unwrap()});
    let original = test_run_registration_identity(&legacy).unwrap();
    assert!(test_run_request_source_owner(&legacy).unwrap().is_none());
    let mut request = legacy.clone();
    request["sourceOwner"] = serde_json::to_value(&pin).unwrap();
    assert_ne!(test_run_registration_identity(&request).unwrap(), original);
    assert_eq!(test_run_request_source_owner(&request).unwrap(), Some(pin));
    for (field, value) in [
        ("binaryPath", json!("engram")),
        ("sourceVersion", json!(2)),
        ("extra", json!(true)),
    ] {
        let mut invalid = request.clone();
        invalid["sourceOwner"][field] = value;
        assert!(test_run_request_source_owner(&invalid).is_err(), "{field}");
    }
    for field in ["sha256", "binaryVersion"] {
        let mut partial = request.clone();
        partial["sourceOwner"][field] = json!("legacy metadata");
        assert!(test_run_request_source_owner(&partial).is_err());
    }
    request["sourceOwner"] = Value::Null;
    assert!(test_run_request_source_owner(&request).is_err());
}

#[test]
fn source_owner_registration_allows_a_program_update_after_the_metadata_boundary() {
    let _clock = SourceTestClock::frozen();
    let fixture = RunFixture::new("source-pin-bytes");
    let session = owner(&fixture);
    configured_owner(&fixture);
    let (pin, _) = observed_owner(
        &fixture.state,
        &session,
        engram_source_now() + ENGRAM_SOURCE_COMMAND_BUDGET,
    )
    .unwrap();
    let id = "test-source-owner-replaced";
    let directory = pinned_run(&fixture, &session, id, &pin);
    fixture
        .state
        .register_test_run_inner_with_source_owner(
            &session,
            registration_request(id, &directory),
            &mut TestRunRegistrationDiagnostics::new(&fixture.state.server_instance_id),
            |state, session, deadline| {
                let observed = observed_owner(state, session, deadline)?;
                fs::write(&pin.binary_path, b"replacement after metadata").unwrap();
                Ok(observed)
            },
        )
        .unwrap();
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(id)
    );
}
