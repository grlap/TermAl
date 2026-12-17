use super::*;

const EAGER_ROOTS: &[&str] = &[
    "federation",
    "codex",
    "preferences",
    "testRunCardsEpoch",
    "engramSessionObligations",
];

fn observed_collect(fixture: &FenceFixture) -> (PersistDelta, Vec<&'static str>) {
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    let delta = fixture.collect();
    scope.finish(true, &PersistTickTimings::default());
    let mut fields = observer.snapshot_at(std::time::Instant::now()).recent[0]
        .counts
        .metadata_cloned_fields
        .iter()
        .copied()
        .filter(|field| !EAGER_ROOTS.contains(field))
        .collect::<Vec<_>>();
    fields.sort_unstable();
    (delta, fields)
}

fn full_units(fixture: &FenceFixture) -> PersistMetadataUnits {
    project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap()
}

fn assert_units(fixture: &FenceFixture, expected: &PersistMetadataUnits) {
    assert_eq!(
        &read_metadata_units_unchecked(metadata_units_connection(fixture)).unwrap(),
        expected
    );
}

#[test]
fn every_metadata_collection_mutable_borrow_marks_its_field() {
    let mut checked = Vec::new();
    macro_rules! touch {
        (borrow, $inner:ident, $field:ident) => {
            let _borrow = &mut *$inner.$field;
        };
        // A history store has no mutable borrow; its no-op retain stamps it
        // exactly as the map's own mutable borrow did.
        (store, $inner:ident, $field:ident) => {
            $inner.$field.retain(|_, _| true);
        };
    }
    macro_rules! check {
        ($field:ident, $wire:literal) => {
            check!($field, $wire, borrow)
        };
        ($field:ident, $wire:literal, $mode:ident) => {{
            let mut fixture = FenceFixture::new();
            fixture.write(&fixture.collect()).unwrap();
            assert!(observed_collect(&fixture).1.is_empty());
            {
                let mut inner = fixture.inner.lock().unwrap();
                // A mutable borrow without a value change is deliberately
                // conservative. Its payload cannot be reached without marking.
                touch!($mode, inner, $field);
            }
            let (delta, fields) = observed_collect(&fixture);
            assert_eq!(fields, vec![$wire]);
            let expected = full_units(&fixture);
            fixture.write(&delta).unwrap();
            assert_units(&fixture, &expected);
            assert!(observed_collect(&fixture).1.is_empty());
            checked.push($wire);
        }};
    }
    check!(projects, "projects");
    check!(
        engram_retired_work_authority_grants,
        "engramRetiredWorkAuthorityGrants"
    );
    check!(engram_work_source_roots, "engramWorkSourceRoots");
    check!(engram_named_root_journal, "engramNamedRootJournal");
    check!(engram_work_naming_history, "engramWorkNamingHistory");
    check!(
        engram_named_root_release_audit,
        "engramNamedRootReleaseAudit"
    );
    check!(engram_source_sightings, "engramSourceSightings");
    check!(
        pending_coordination_scope_deletions,
        "pendingCoordinationScopeDeletions"
    );
    check!(
        pending_response_board_project_detachments,
        "pendingResponseBoardProjectDetachments"
    );
    check!(
        ignored_discovered_codex_thread_ids,
        "ignoredDiscoveredCodexThreadIds"
    );
    check!(orchestrator_instances, "orchestratorInstances");
    check!(delegation_waits, "delegationWaits");
    check!(test_run_cards, "testRunCards");
    check!(test_run_registrations, "testRunRegistrations", store);
    check!(test_run_observations, "testRunObservations", store);
    check!(test_run_compacted, "testRunCompacted", store);
    check!(test_run_waits, "testRunWaits");
    check!(remote_test_run_facts, "remoteTestRunFacts");
    check!(workspace_layouts, "workspaceLayouts");

    let fixture = FenceFixture::new();
    let mut inventory = full_units(&fixture)
        .into_iter()
        .filter_map(|((field, key), (kind, _))| {
            (key.is_empty()
                && matches!(kind.as_str(), "array" | "object")
                && !EAGER_ROOTS.contains(&field.as_str())
                && field != "sessions")
                .then_some(field)
        })
        .collect::<Vec<_>>();
    checked.sort_unstable();
    inventory.sort_unstable();
    assert_eq!(
        checked, inventory,
        "the sweep covers every persisted collection descriptor"
    );
}

#[test]
fn metadata_wrappers_track_vec_map_set_families_and_leave_reads_clean() {
    let mut vector: PersistTracked<Vec<u64>> = vec![1].into();
    let before = vector.stamp();
    assert_eq!(vector.iter().copied().collect::<Vec<_>>(), vec![1]);
    assert!(vector.stamp() == before);
    vector.push(2);
    assert!(vector.stamp() != before);
    let before = vector.stamp();
    *vector.get_mut(0).unwrap() = 3;
    assert!(vector.stamp() != before);
    let before = vector.stamp();
    for value in &mut vector {
        *value += 1;
    }
    assert!(vector.stamp() != before);

    let mut map: PersistTracked<BTreeMap<String, String>> =
        BTreeMap::from([("key".into(), "v".into())]).into();
    let before = map.stamp();
    assert_eq!(map.get("key").unwrap(), "v");
    assert!(map.stamp() == before);
    map.get_mut("key").unwrap().push('2');
    assert!(map.stamp() != before);
    let before = map.stamp();
    map.entry("new".into()).or_default().push('x');
    assert!(map.stamp() != before);
    let before = map.stamp();
    let _ = std::mem::take(&mut *map);
    assert!(map.stamp() != before);

    let mut set: PersistTracked<BTreeSet<String>> = BTreeSet::from(["a".into()]).into();
    let before = set.stamp();
    assert!(set.contains("a"));
    assert!(set.stamp() == before);
    set.insert("b".into());
    assert!(set.stamp() != before);
    let before = set.stamp();
    set.retain(|value| value != "a");
    assert!(set.stamp() != before);
}

#[test]
fn whole_wrapper_swap_take_and_restore_cannot_reuse_a_clean_field_stamp() {
    let mut fixture = FenceFixture::new();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .pending_coordination_scope_deletions
            .insert("scope".into());
        inner
            .ignored_discovered_codex_thread_ids
            .insert("thread".into());
    }
    fixture.write(&fixture.collect()).unwrap();
    {
        let mut inner = fixture.inner.lock().unwrap();
        let StateInner {
            pending_coordination_scope_deletions,
            ignored_discovered_codex_thread_ids,
            ..
        } = &mut *inner;
        std::mem::swap(
            pending_coordination_scope_deletions,
            ignored_discovered_codex_thread_ids,
        );
    }
    let (delta, fields) = observed_collect(&fixture);
    assert_eq!(
        fields,
        vec![
            "ignoredDiscoveredCodexThreadIds",
            "pendingCoordinationScopeDeletions"
        ]
    );
    fixture.write(&delta).unwrap();
    assert_units(&fixture, &full_units(&fixture));

    let saved = std::mem::take(
        &mut fixture
            .inner
            .lock()
            .unwrap()
            .ignored_discovered_codex_thread_ids,
    );
    let (delta, fields) = observed_collect(&fixture);
    assert_eq!(fields, vec!["ignoredDiscoveredCodexThreadIds"]);
    fixture.write(&delta).unwrap();
    assert_units(&fixture, &full_units(&fixture));
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids = saved;
    let (delta, fields) = observed_collect(&fixture);
    assert_eq!(fields, vec!["ignoredDiscoveredCodexThreadIds"]);
    fixture.write(&delta).unwrap();
    assert_units(&fixture, &full_units(&fixture));
}

#[test]
fn failed_metadata_write_does_not_adopt_collection_generations() {
    let mut fixture = FenceFixture::new();
    fixture.write(&fixture.collect()).unwrap();
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("retry".into());
    metadata_units_connection(&fixture).execute_batch(
        "CREATE TEMP TRIGGER refuse_collection BEFORE INSERT ON state_metadata_units
         WHEN new.field_name='ignoredDiscoveredCodexThreadIds' BEGIN SELECT RAISE(ABORT,'refuse'); END;"
    ).unwrap();
    assert!(fixture.write(&fixture.collect()).is_err());
    let (delta, fields) = observed_collect(&fixture);
    assert_eq!(fields, vec!["ignoredDiscoveredCodexThreadIds"]);
    // The failed writer discards its connection and its TEMP trigger.
    assert!(fixture.cache.connection.is_none());
    fixture.write(&delta).unwrap();
    assert!(observed_collect(&fixture).1.is_empty());
    assert_units(&fixture, &full_units(&fixture));
}

#[test]
fn mutation_after_capture_is_deferred_without_losing_its_generation() {
    let mut fixture = FenceFixture::new();
    fixture.write(&fixture.collect()).unwrap();
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("first".into());
    let first_expected = full_units(&fixture);
    let first = fixture.collect();
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("second".into());
    fixture.write(&first).unwrap();
    assert_units(&fixture, &first_expected);
    let (second, fields) = observed_collect(&fixture);
    assert_eq!(fields, vec!["ignoredDiscoveredCodexThreadIds"]);
    fixture.write(&second).unwrap();
    assert_units(&fixture, &full_units(&fixture));
}

#[test]
fn sparse_capture_reopens_cache_and_reloads_identical_units() {
    let mut fixture = FenceFixture::new();
    fixture.wait_record("retained-wait");
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("retained".into());
    fixture.write(&fixture.collect()).unwrap();
    let expected = full_units(&fixture);
    fixture.cache = SqlitePersistConnectionCache::new();
    let (delta, fields) = observed_collect(&fixture);
    assert!(fields.is_empty());
    fixture.write(&delta).unwrap();
    assert_units(&fixture, &expected);
    let loaded = load_state(&fixture.root.path().join("termal.sqlite"))
        .unwrap()
        .unwrap();
    let mut actual = project_metadata_units(&PersistedState::metadata_from_inner(&loaded)).unwrap();
    let mut expected_after_boot = expected;
    // Startup binds the local host identity to this store. Every collection
    // and all other roots must still reload byte-for-byte.
    actual.retain(|(field, _), _| field != "federation");
    expected_after_boot.retain(|(field, _), _| field != "federation");
    assert_eq!(actual, expected_after_boot);
    let mut expected_federation = fixture.inner.lock().unwrap().federation.clone();
    expected_federation.local =
        Some(read_federation_host_identity(metadata_units_connection(&fixture)).unwrap());
    expected_federation.store_binding = normalize_local_user_facing_path(
        &fs::canonicalize(fixture.root.path().join("termal.sqlite"))
            .unwrap()
            .to_string_lossy(),
    );
    assert_eq!(loaded.federation, expected_federation);
}

#[test]
fn edited_sparse_images_preserve_insert_clear_and_whole_replacement() {
    for operation in ["insert", "clear", "replace"] {
        let mut fixture = FenceFixture::new();
        fixture
            .inner
            .lock()
            .unwrap()
            .ignored_discovered_codex_thread_ids
            .insert("original".into());
        fixture.write(&fixture.collect()).unwrap();
        let mut delta = fixture.collect();
        assert!(
            delta
                .metadata
                .metadata_collection_is_omitted("ignoredDiscoveredCodexThreadIds")
        );
        match operation {
            "insert" => {
                delta
                    .metadata
                    .ignored_discovered_codex_thread_ids
                    .insert("edited".into());
            }
            "clear" => delta.metadata.ignored_discovered_codex_thread_ids.clear(),
            "replace" => delta.metadata.ignored_discovered_codex_thread_ids = Default::default(),
            _ => unreachable!(),
        }
        delta.metadata = delta.metadata.clone().metadata_only();
        assert!(
            !delta
                .metadata
                .metadata_collection_is_omitted("ignoredDiscoveredCodexThreadIds")
        );
        fixture.write(&delta).unwrap();
        let stored = metadata_units_metadata(metadata_units_connection(&fixture));
        let expected = if operation == "insert" {
            BTreeSet::from(["edited".to_string()])
        } else {
            BTreeSet::new()
        };
        assert_eq!(*stored.ignored_discovered_codex_thread_ids, expected);
        let (next, fields) = observed_collect(&fixture);
        assert_eq!(fields, vec!["ignoredDiscoveredCodexThreadIds"]);
        fixture.write(&next).unwrap();
        assert_units(&fixture, &full_units(&fixture));
    }
}

#[test]
fn editing_a_selected_image_does_not_adopt_its_source_generation() {
    let mut fixture = FenceFixture::new();
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("source".into());
    let mut delta = fixture.collect();
    delta.metadata.ignored_discovered_codex_thread_ids.clear();
    fixture.write(&delta).unwrap();
    let (next, fields) = observed_collect(&fixture);
    assert!(fields.contains(&"ignoredDiscoveredCodexThreadIds"));
    fixture.write(&next).unwrap();
    assert_units(&fixture, &full_units(&fixture));
    assert!(observed_collect(&fixture).1.is_empty());
}

#[test]
fn omitted_root_selection_cannot_prove_a_release_by_absence() {
    let mut fixture = FenceFixture::new();
    let selection = EngramWorkSourceRoot {
        store: EngramAuthorityStoreKey {
            database_path: fixture.root.path().join("authority.db"),
            project_id: "example/project".into(),
        },
        work_id: "work".into(),
        short_ref: "work".into(),
        claim_id: "claim".into(),
        claim_fence: 1,
        root: fixture.root.path().to_string_lossy().into_owned(),
        common_dir_key: "repo".into(),
        named_by_session: "session".into(),
        named_at: stamp_now(),
        generation: 1,
    };
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_source_roots
        .push(selection.clone());
    fixture.write(&fixture.collect()).unwrap();
    let audit = EngramNamedRootReleaseAudit {
        id: "release".into(),
        acknowledged: false,
        selection,
        route: "operator".into(),
        reason: "test".into(),
        requested_by: None,
        own_requester_session: None,
        lifecycle: "open".into(),
        released_at: stamp_now(),
        authority_owner: None,
        phase: None,
    };
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_named_root_release_audit
        .push(audit.clone());
    let waiter = fixture.enqueue(PersistFenceTarget::EngramNamedRootRelease(Box::new(audit)));
    fixture.receive(false);
    let delta = fixture.collect();
    assert!(
        delta
            .metadata
            .metadata_collection_is_omitted("engramWorkSourceRoots")
    );
    assert!(!fixture.batch.pending[0].target.is_in_delta(&delta));
    fixture.write(&delta).unwrap();
    assert_eq!(poll(&waiter), None);
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_source_roots
        .clear();
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&waiter), Some(Ok(())));
}

#[test]
fn synchronous_full_write_publishes_stamps_before_a_wrapper_is_restored() {
    let mut fixture = FenceFixture::new();
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("original".into());
    fixture.write(&fixture.collect()).unwrap();
    {
        let mut inner = fixture.inner.lock().unwrap();
        let original = std::mem::replace(
            &mut inner.ignored_discovered_codex_thread_ids,
            BTreeSet::from(["synchronous".to_string()]).into(),
        );
        persist_state(&fixture.root.path().join("termal.sqlite"), &inner).unwrap();
        inner.ignored_discovered_codex_thread_ids = original;
    }
    let (delta, fields) = observed_collect(&fixture);
    assert_eq!(fields, vec!["ignoredDiscoveredCodexThreadIds"]);
    fixture.write(&delta).unwrap();
    assert_units(&fixture, &full_units(&fixture));
    assert!(observed_collect(&fixture).1.is_empty());
}

#[test]
fn wrapper_round_trip_without_a_commit_keeps_the_clean_stamp() {
    let mut fixture = FenceFixture::new();
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("original".into());
    fixture.write(&fixture.collect()).unwrap();
    {
        let mut inner = fixture.inner.lock().unwrap();
        let original = std::mem::take(&mut inner.ignored_discovered_codex_thread_ids);
        inner.ignored_discovered_codex_thread_ids = original;
    }
    let (delta, fields) = observed_collect(&fixture);
    assert!(fields.is_empty());
    fixture.write(&delta).unwrap();
    assert_units(&fixture, &full_units(&fixture));
}

#[test]
fn persist_tracked_map_keyed_helpers_stamp_only_on_real_change_and_survive_unwind() {
    let mut map: PersistTracked<BTreeMap<String, String>> =
        BTreeMap::from([("a".into(), "one".into())]).into();
    let stamp = map.stamp();

    assert!(matches!(
        map.update_if_changed("missing", |value| value.push('!')),
        PersistMapUpdateOutcome::Missing
    ));
    assert_eq!(map.stamp(), stamp);

    assert!(matches!(
        map.update_if_changed("a", |value| value.len()),
        PersistMapUpdateOutcome::Unchanged(3)
    ));
    assert_eq!(map.stamp(), stamp);

    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = map.update_if_changed("a", |value| {
            value.push_str("-dirty");
            panic!("unwind inside update_if_changed");
        });
    }));
    assert!(unwound.is_err());
    assert_eq!(map.get("a").map(String::as_str), Some("one"));
    assert_eq!(map.stamp(), stamp);

    let mut on_change_calls = 0usize;
    let (changed, previous) = map.insert_if_changed("a".into(), "one".into(), |_, _, _| {
        on_change_calls += 1;
    });
    assert!(!changed);
    assert_eq!(previous.as_deref(), Some("one"));
    assert_eq!(on_change_calls, 0);
    assert_eq!(map.stamp(), stamp);

    assert!(map.remove_if_present("missing").is_none());
    assert_eq!(map.stamp(), stamp);

    let outcome = map.update_if_changed("a", |value| {
        value.push_str("-two");
        value.len()
    });
    assert!(matches!(
        outcome,
        PersistMapUpdateOutcome::Changed { ref previous, result: 7 } if previous == "one"
    ));
    assert_eq!(map.get("a").map(String::as_str), Some("one-two"));
    assert_ne!(map.stamp(), stamp);

    let after_update = map.stamp();
    let (changed, previous) = map.insert_if_changed("a".into(), "three".into(), |_, _, _| {
        on_change_calls += 1;
    });
    assert!(changed);
    assert_eq!(previous.as_deref(), Some("one-two"));
    assert_eq!(on_change_calls, 1);
    assert_ne!(map.stamp(), after_update);

    let after_insert = map.stamp();
    assert_eq!(map.remove_if_present("a").as_deref(), Some("three"));
    assert_ne!(map.stamp(), after_insert);
}

#[test]
fn noop_and_missing_history_store_updates_omit_collections_from_delta_capture() {
    let mut fixture = FenceFixture::new();
    let state = test_app_state();
    let project_id = state
        .create_project(CreateProjectRequest {
            name: Some("Capture".to_owned()),
            root_path: fixture.root.path().to_string_lossy().into_owned(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap()
        .project_id;
    let session_id =
        create_test_project_session(&state, Agent::Codex, &project_id, fixture.root.path());
    state.note_engram_command_started(
        &session_id,
        &EngramObservationProvenance::Ambient,
        "seed-obs",
        Some("cargo test"),
        Some(&fixture.root.path().to_string_lossy()),
    );
    let seed_obs = state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .next()
        .unwrap()
        .clone();
    let seed_key = seed_obs.execution_id.clone();
    let seed_reg = TestRunRegistration {
        run_id: "test-seed-1".to_owned(),
        native_origin: None,
        causal_binding: None,
        typed_launch_admitted: false,
        pending_plain_writer: Default::default(),
        native_completion: None,
        native_completion_refusal: None,
        source_owner: None,
        project_id: Some(project_id.clone()),
        run_directory: fixture.root.path().to_string_lossy().into_owned(),
        locator_identity: None,
        worktree: fixture.root.path().to_string_lossy().into_owned(),
        request_identity: "req-1".to_owned(),
        initiating_session_id: session_id.clone(),
        owning_session_id: session_id.clone(),
        creator_pid: None,
        registered_at: "2026-12-15T00:00:00Z".to_owned(),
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
        validated_unbound: false,
        monitoring_interrupted_at: None,
        verification_record: None,
        retired_check_disposition: None,
        settlement_notice_undelivered: false,
    };
    let seed_compacted = TestRunCompacted {
        compacted: true,
        request_identity: None,
        summary: seed_obs.summary.clone(),
        registration: Some(seed_reg.clone()),
        observations: vec![seed_obs.clone()],
        request_stamp: None,
        results_stamp: None,
        reason: "seed".to_owned(),
        artifact_conflict: false,
        artifact_unavailable: true,
    };

    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_observations
            .insert(seed_key.clone(), seed_obs.clone());
        inner
            .test_run_registrations
            .insert("test-seed-1".to_owned(), seed_reg.clone());
        inner
            .test_run_compacted
            .insert("test-seed-1".to_owned(), seed_compacted.clone());
    }
    fixture.write(&fixture.collect()).unwrap();
    assert!(observed_collect(&fixture).1.is_empty());

    // Missing keys, no-op closures, equal inserts, and missing removals must
    // leave all three collections omitted from the next delta capture.
    {
        let mut inner = fixture.inner.lock().unwrap();
        assert!(
            inner
                .test_run_observations
                .update("missing", |_| ())
                .is_none()
        );
        assert!(
            inner
                .test_run_observations
                .update_unindexed_fields("missing", |_| ())
                .is_none()
        );
        assert!(
            inner
                .test_run_observations
                .update(&seed_key, |_| ())
                .is_some()
        );
        assert!(
            inner
                .test_run_observations
                .update_unindexed_fields(&seed_key, |_| ())
                .is_some()
        );
        assert_eq!(
            inner
                .test_run_observations
                .insert(seed_key.clone(), seed_obs.clone()),
            Some(seed_obs)
        );
        assert!(inner.test_run_observations.remove("missing").is_none());

        assert!(
            inner
                .test_run_registrations
                .update("missing", |_| ())
                .is_none()
        );
        assert!(
            inner
                .test_run_registrations
                .update("test-seed-1", |_| ())
                .is_some()
        );
        assert_eq!(
            inner
                .test_run_registrations
                .insert("test-seed-1".to_owned(), seed_reg.clone()),
            Some(seed_reg)
        );
        assert!(inner.test_run_registrations.remove("missing").is_none());

        assert!(inner.test_run_compacted.update("missing", |_| ()).is_none());
        assert!(
            inner
                .test_run_compacted
                .update("test-seed-1", |_| ())
                .is_some()
        );
        assert_eq!(
            inner
                .test_run_compacted
                .insert("test-seed-1".to_owned(), seed_compacted.clone()),
            Some(seed_compacted)
        );
        assert!(inner.test_run_compacted.remove("missing").is_none());
    }

    let (delta, fields) = observed_collect(&fixture);
    assert!(
        fields.is_empty(),
        "no-op and missing mutations must not mark any collection for capture: {fields:?}"
    );
    for field in [
        "testRunObservations",
        "testRunCompacted",
        "testRunRegistrations",
    ] {
        assert!(
            delta.metadata.metadata_collection_is_omitted(field),
            "{field} should remain omitted"
        );
    }

    // One real change marks only that collection for capture.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_observations
            .update_unindexed_fields(&seed_key, |row| {
                row.validated_unbound = !row.validated_unbound;
            });
    }
    let (delta, fields) = observed_collect(&fixture);
    assert_eq!(fields, vec!["testRunObservations"]);
    assert!(
        !delta
            .metadata
            .metadata_collection_is_omitted("testRunObservations")
    );
    assert!(
        delta
            .metadata
            .metadata_collection_is_omitted("testRunCompacted")
    );
    assert!(
        delta
            .metadata
            .metadata_collection_is_omitted("testRunRegistrations")
    );
}
