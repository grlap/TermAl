//! Compact PersistMetadataUnitCache retention, collision, rollback, and keyed-fence tests.

use super::*;

fn stage2_compact_seed_project(id: &str, name: &str, root: &std::path::Path) -> Project {
    Project {
        id: id.to_owned(),
        name: name.to_owned(),
        root_path: root.to_string_lossy().into_owned(),
        remote_id: LOCAL_REMOTE_ID.to_owned(),
        remote_project_id: None,
        environment: ProjectEnvironment::default(),
        engram: None,
        engram_cleanup_warning: None,
    }
}

fn stage2_compact_reload_sqlite(fixture: &FenceFixture) -> StateInner {
    let db_path = fixture.root.path().join("termal.sqlite");
    let mut timings = BootStateLoadTimings::new(false);
    let (loaded, _conn) =
        load_state_from_sqlite_with_timings(&db_path, false, &mut timings).unwrap();
    loaded.expect("reloaded state must exist")
}

#[test]
fn stage2_compact_metadata_unit_cache_retains_zero_json_bytes_and_zero_unchanged_reads() {
    let mut fixture = FenceFixture::new();
    let project_id = "proj-compact-cache";
    let session_id = metadata_units_session(&fixture);
    let obs = stage2_c2_seed_observation(&fixture, "obs-compact-1");
    let reg = stage2_c2_seed_registration(
        "reg-compact-1",
        project_id,
        fixture.root.path(),
        &session_id,
    );
    let cmp = stage2_c2_seed_compacted("cmp-compact-1", &reg, &obs);
    let obligation_root = fixture.root.path().join("compact-obligation");
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 2;
        inner.federation.store_binding = "C:/example/termal.sqlite".into();
        *inner.test_run_cards_epoch = Some("2026-12-16T00:00:00.000Z".to_owned());
        inner.projects.push(stage2_compact_seed_project(
            project_id,
            "Compact Cache Project",
            fixture.root.path(),
        ));
        inner
            .test_run_registrations
            .insert("reg-compact-1".to_owned(), reg);
        inner
            .test_run_observations
            .insert(obs.execution_id.clone(), obs);
        inner
            .test_run_compacted
            .insert("cmp-compact-1".to_owned(), cmp);
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "work-c1", 1));
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(
                json!({"scope": "compact", "payload": "historical-sighting-body"}),
            ));
        inner
            .engram_session_obligations
            .entries
            .push(sample_stage2_obligation(&obligation_root, "obl-compact-1"));
    }

    // Tick 1: cold write warms compact metadata cache and federation cache.
    fixture.write(&fixture.collect()).unwrap();
    let full_after_tick1 = project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap();
    let total_durable_json_bytes: usize = full_after_tick1.values().map(|(_, v)| v.len()).sum();
    assert!(total_durable_json_bytes > 0);
    {
        let cache = fixture.cache.metadata_units.as_ref().unwrap();
        assert_eq!(cache.units, summarize_metadata_units(&full_after_tick1));
        assert_eq!(
            cache.retained_json_bytes(),
            0,
            "committed compact cache must retain 0 raw JSON bytes"
        );
        assert!(cache.deferred_checkpoint_ledger.is_none());
        assert!(cache.changed_checkpoint_owners.is_empty());
        assert!(cache.fence_index.is_some());
        assert_eq!(
            cache.field_totals,
            compute_metadata_unit_field_totals(&full_after_tick1)
        );
        assert_eq!(
            cache
                .field_totals
                .values()
                .map(|totals| totals.encoded_bytes)
                .sum::<usize>(),
            total_durable_json_bytes
        );
    }

    // Tick 1b: cold reload with fence indexing enabled reads each stored row
    // exactly once (no second scan of the five fence-indexed fields).
    fixture.cache.metadata_units = None;
    fixture.inner.lock().unwrap().revision += 1;
    let cold_reload_delta = fixture.collect();
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    fixture.write(&cold_reload_delta).unwrap();
    let cold_reload_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    assert_eq!(
        cold_reload_query.rows_decoded,
        full_after_tick1.len(),
        "cold reload with fence indexing must build the index from the single loaded pass"
    );
    assert!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .fence_index
            .is_some()
    );
    assert_eq!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .retained_json_bytes(),
        0
    );

    // Tick 2: unchanged revision-only delta (including populated testRunCardsEpoch)
    // PK-reads only the 5 O(1) eager scalar roots (zero omitted collection rows,
    // zero fullscans) and retains zero JSON or reconstructable payload bytes.
    fixture.inner.lock().unwrap().revision += 1;
    let delta = fixture.collect();
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    reset_test_checkpoint_write_cut_stats();
    fixture.write(&delta).unwrap();
    let query_stats = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let write_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(
        query_stats.rows_decoded, 5,
        "unchanged revision-only delta must PK-read only the 5 O(1) eager scalar roots: {query_stats:?}"
    );
    assert_eq!(query_stats.fullscan_steps, 0);
    assert_eq!(write_stats.omitted_entries_cloned, 0);
    assert_eq!(write_stats.federation_cache_hits, 1);
    assert_eq!(write_stats.federation_full_checks, 0);
    assert_eq!(test_checkpoint_write_cut_stats().ledger_parses, 0);
    assert_eq!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .retained_json_bytes(),
        0
    );
    stage2_c2_assert_sqlite_and_totals(&fixture);
}

#[test]
fn stage2_compact_metadata_unit_cache_round_trip_insert_update_delete_and_totals() {
    let mut fixture = FenceFixture::new();
    let project_id = "proj-rt";
    let session_id = metadata_units_session(&fixture);
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.projects.push(stage2_compact_seed_project(
            project_id,
            "Initial Name",
            fixture.root.path(),
        ));
        inner.test_run_registrations.insert(
            "reg-a".to_owned(),
            stage2_c2_seed_registration("reg-a", project_id, fixture.root.path(), &session_id),
        );
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "work-rt-1", 1));
    }
    fixture.write(&fixture.collect()).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Insert across patched map, patched vec, and non-patched collection.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.projects.push(stage2_compact_seed_project(
            "proj-rt-2",
            "Second Project",
            fixture.root.path(),
        ));
        inner.test_run_registrations.insert(
            "reg-b".to_owned(),
            stage2_c2_seed_registration("reg-b", project_id, fixture.root.path(), &session_id),
        );
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "work-rt-2", 1));
    }
    fixture.write(&fixture.collect()).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Update across all three collections.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.projects[0].name = "Renamed Project Long Value".to_owned();
        inner
            .test_run_registrations
            .update("reg-a", |row| row.validated_unbound = true);
        inner
            .engram_work_naming_history
            .find_mut(|row| row.work_id == "work-rt-1")
            .unwrap()
            .revision = 4;
    }
    fixture.write(&fixture.collect()).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Delete from patched map and non-patched collection.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.projects.retain(|project| project.id != "proj-rt-2");
        inner.test_run_registrations.remove("reg-b");
    }
    fixture.write(&fixture.collect()).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Cold reload from SQLite reproduces exact persisted state.
    let reloaded = stage2_compact_reload_sqlite(&fixture);
    let expected_inner = fixture.inner.lock().unwrap();
    assert_eq!(reloaded.projects.len(), 1);
    assert_eq!(reloaded.projects[0].name, "Renamed Project Long Value");
    assert_eq!(
        *reloaded.test_run_registrations,
        *expected_inner.test_run_registrations
    );
    assert_eq!(
        *reloaded.engram_work_naming_history,
        *expected_inner.engram_work_naming_history
    );
}

#[test]
fn stage2_compact_metadata_unit_cache_detects_same_length_mutation_on_identical_tag() {
    with_test_metadata_unit_tag_override(0x55aa_55aa_55aa_55aa, || {
        let mut fixture = FenceFixture::new();
        let project_id = "proj-tag-eq";
        let session_id = metadata_units_session(&fixture);
        let obligation_root = fixture.root.path().join("tag-obl");
        let mut reg =
            stage2_c2_seed_registration("run-aaaa", project_id, fixture.root.path(), &session_id);
        reg.run_directory = "/tmp/alpha-1111".to_owned();
        {
            let mut inner = fixture.inner.lock().unwrap();
            inner.projects.push(stage2_compact_seed_project(
                project_id,
                "alpha-11",
                fixture.root.path(),
            ));
            inner
                .test_run_registrations
                .insert("reg-same-len".to_owned(), reg);
            inner
                .engram_session_obligations
                .entries
                .push(sample_stage2_obligation(&obligation_root, "obl-aaaa"));
            inner
                .engram_source_sightings
                .push(EngramSourceSightingOwner(json!({"sighting": "same-1111"})));
            inner
                .engram_source_sightings
                .push(EngramSourceSightingOwner(json!({"sighting": "same-2222"})));
        }
        fixture.write(&fixture.collect()).unwrap();
        let gen_after_seed = fixture.cache.metadata_units.as_ref().unwrap().generation;

        // 1. Patched map same-length mutation under forced identical tag:
        //    summary (kind, encoded_bytes, tag) is identical, so the writer must
        //    PK-verify the exact SQLite row and persist the new payload.
        let key = (
            "testRunRegistrations".to_owned(),
            "/reg-same-len".to_owned(),
        );
        let before_summary = fixture.cache.metadata_units.as_ref().unwrap().units[&key];
        {
            let mut inner = fixture.inner.lock().unwrap();
            inner.test_run_registrations.update("reg-same-len", |row| {
                row.run_directory = "/tmp/omega-2222".to_owned();
            });
        }
        let patched_delta = fixture.collect();
        assert!(
            patched_delta
                .metadata
                .metadata_collection_is_patched("testRunRegistrations")
        );
        let desired_units = project_metadata_units_with_patches(&patched_delta.metadata)
            .unwrap()
            .0;
        let desired_summary = PersistMetadataUnitSummary::from_unit(&key, &desired_units[&key]);
        assert_eq!(
            before_summary, desired_summary,
            "fixture must exercise exact (kind, encoded_bytes, tag) collision"
        );
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        fixture.write(&patched_delta).unwrap();
        let patch_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
        // 5 O(1) eager scalar roots + 1 patched map descriptor + 1 collided entry.
        assert_eq!(patch_query.rows_decoded, 7);
        assert_eq!(patch_query.fullscan_steps, 0);
        assert!(fixture.cache.metadata_units.as_ref().unwrap().generation > gen_after_seed);
        stage2_c2_assert_sqlite_and_totals(&fixture);

        // 2. Non-patched collection (`projects`) same-length mutation under forced identical tag.
        let gen_before_project = fixture.cache.metadata_units.as_ref().unwrap().generation;
        fixture.inner.lock().unwrap().projects[0].name = "omega-22".to_owned();
        fixture.write(&fixture.collect()).unwrap();
        assert!(fixture.cache.metadata_units.as_ref().unwrap().generation > gen_before_project);
        stage2_c2_assert_sqlite_and_totals(&fixture);

        // 3. `engramSessionObligations` same-length mutation under forced identical tag.
        let gen_before_obl = fixture.cache.metadata_units.as_ref().unwrap().generation;
        fixture
            .inner
            .lock()
            .unwrap()
            .engram_session_obligations
            .entries[0]
            .id = "obl-bbbb".to_owned();
        fixture.write(&fixture.collect()).unwrap();
        assert!(fixture.cache.metadata_units.as_ref().unwrap().generation > gen_before_obl);
        stage2_c2_assert_sqlite_and_totals(&fixture);

        // 4. `PersistFenceMetadataIndex` sighting tag collision: both colliding
        //    sightings match exact SQLite rows, while an absent third sighting
        //    sharing the identical tag is rejected.
        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        assert!(cache_ref.unwrap().fence_index.is_some());
        let first = EngramSourceSightingOwner(json!({"sighting": "same-1111"}));
        let second = EngramSourceSightingOwner(json!({"sighting": "same-2222"}));
        let absent = EngramSourceSightingOwner(json!({"sighting": "same-3333"}));
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        assert!(
            PersistFenceTarget::EngramSourceSightingHistory(Box::new(first))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            PersistFenceTarget::EngramSourceSightingHistory(Box::new(second))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            !PersistFenceTarget::EngramSourceSightingHistory(Box::new(absent))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert_eq!(
            TEST_METADATA_UNIT_QUERY_STATS
                .with(|cell| cell.get())
                .fullscan_steps,
            0
        );

        let reloaded = stage2_compact_reload_sqlite(&fixture);
        assert_eq!(
            reloaded
                .test_run_registrations
                .get("reg-same-len")
                .unwrap()
                .run_directory,
            "/tmp/omega-2222"
        );
        assert_eq!(reloaded.projects[0].name, "omega-22");
        assert_eq!(
            reloaded.engram_session_obligations.entries[0].id,
            "obl-bbbb"
        );
    });
}

#[test]
fn stage2_compact_metadata_unit_cache_rollback_and_revalidate_preserve_integrity() {
    let mut fixture = FenceFixture::new();
    let project_id = "proj-rb";
    let session_id = metadata_units_session(&fixture);
    let obligation_root = fixture.root.path().join("rb-obl");
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.projects.push(stage2_compact_seed_project(
            project_id,
            "Before Rollback",
            fixture.root.path(),
        ));
        inner.test_run_registrations.insert(
            "reg-rb".to_owned(),
            stage2_c2_seed_registration("reg-rb", project_id, fixture.root.path(), &session_id),
        );
        inner
            .engram_session_obligations
            .entries
            .push(sample_stage2_obligation(&obligation_root, "obl-rb-1111"));
    }
    fixture.write(&fixture.collect()).unwrap();
    let committed_before_rollback =
        read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap();

    // 1. Rollback inside SQLite must never publish an uncommitted cache.
    metadata_units_connection(&fixture)
        .execute_batch(
            "CREATE TEMP TRIGGER fail_metadata_update
             BEFORE UPDATE ON main.state_metadata_units
             BEGIN
                 SELECT RAISE(ABORT, 'injected metadata rollback');
             END;",
        )
        .unwrap();
    fixture.inner.lock().unwrap().projects[0].name = "Rolled Back Name".to_owned();
    let failing_delta = fixture.collect();
    assert!(fixture.write(&failing_delta).is_err());
    assert!(
        fixture.cache.metadata_units.is_none(),
        "failed/rolled-back write must never publish an uncommitted compact cache"
    );
    let verify_conn =
        rusqlite::Connection::open(fixture.root.path().join("termal.sqlite")).unwrap();
    assert_eq!(
        read_metadata_units_unchecked(&verify_conn).unwrap(),
        committed_before_rollback
    );
    drop(verify_conn);

    // Next tick reopens cleanly (temp trigger was bound to the invalidated
    // connection), commits, and re-warms compact cache.
    fixture.write(&fixture.collect()).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // 2. Revalidate under forced identical tag + equal-length same-connection tamper
    //    on omitted `engramSessionObligations` must still refuse with
    //    PersistMetadataSnapshotStale and repair via recapture. Warm the cache
    //    inside the same tag override so cached and tampered summaries collide.
    with_test_metadata_unit_tag_override(0x1122_3344_5566_7788, || {
        fixture.cache.metadata_units = None;
        fixture.inner.lock().unwrap().revision += 1;
        fixture.write(&fixture.collect()).unwrap();
        let obl_key = ("engramSessionObligations".to_owned(), "/entries".to_owned());
        let cached_summary = fixture.cache.metadata_units.as_ref().unwrap().units[&obl_key];

        let conn = metadata_units_connection(&fixture);
        let original_entries: String = conn
            .query_row(
                "SELECT value_json FROM state_metadata_units
                 WHERE field_name = 'engramSessionObligations' AND item_key = '/entries'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let tampered_entries = original_entries.replace("obl-rb-1111", "obl-rb-9999");
        assert_eq!(original_entries.len(), tampered_entries.len());
        assert_ne!(original_entries, tampered_entries);
        let tampered_summary = PersistMetadataUnitSummary::from_unit(
            &obl_key,
            &("entry".to_owned(), tampered_entries.clone()),
        );
        assert_eq!(
            cached_summary, tampered_summary,
            "Revalidate fixture must exercise identical cached and tampered summaries"
        );
        conn.execute(
            "UPDATE state_metadata_units SET value_json = ?1
             WHERE field_name = 'engramSessionObligations' AND item_key = '/entries'",
            [&tampered_entries],
        )
        .unwrap();

        fixture.inner.lock().unwrap().revision += 1;
        let diverged = fixture.collect();
        assert!(
            diverged
                .metadata
                .metadata_collection_is_omitted("engramSessionObligations")
        );
        let err = fixture.write(&diverged).unwrap_err();
        assert!(
            err.downcast_ref::<PersistMetadataSnapshotStale>().is_some(),
            "Revalidate must reject equal-length tampered omitted obligations even with identical tag: {err:#}"
        );
        assert!(fixture.cache.metadata_units.is_none());

        let repaired = fixture.collect();
        assert!(
            !repaired
                .metadata
                .metadata_collection_is_omitted("engramSessionObligations")
        );
        fixture.write(&repaired).unwrap();
        stage2_c2_assert_sqlite_and_totals(&fixture);
    });
}

#[test]
fn stage2_compact_metadata_unit_cache_keyed_fence_survives_updates_and_invalidation() {
    let mut fixture = FenceFixture::new();
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.path().join("authority.db"),
        project_id: "example/project".to_owned(),
    };
    let sighting_initial = EngramSourceSightingOwner(json!({"sighting": "fence-initial"}));
    let sighting_added = EngramSourceSightingOwner(json!({"sighting": "fence-added"}));
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "work-f1", 1));
        inner.engram_source_sightings.push(sighting_initial.clone());
    }
    fixture.write(&fixture.collect()).unwrap();
    let old_authority =
        EngramAuthorityImage::capture(&fixture.inner.lock().unwrap(), &store, "work-f1").unwrap();

    // Warm keyed fence succeeds with zero fullscan steps.
    {
        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        assert!(cache_ref.unwrap().fence_index.is_some());
        assert_eq!(cache_ref.unwrap().retained_json_bytes(), 0);
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        assert!(
            PersistFenceTarget::EngramWorkAuthority(Box::new(old_authority.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            PersistFenceTarget::EngramSourceSightingHistory(Box::new(sighting_initial.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert_eq!(
            TEST_METADATA_UNIT_QUERY_STATS
                .with(|cell| cell.get())
                .fullscan_steps,
            0
        );
    }

    // Incremental update of an existing naming-history entry + append of a new sighting
    // updates the compact fence index in place without retained raw JSON.
    let updated_authority = {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .engram_work_naming_history
            .find_mut(|row| row.work_id == "work-f1")
            .unwrap()
            .revision = 2;
        inner.engram_source_sightings.push(sighting_added.clone());
        EngramAuthorityImage::capture(&inner, &store, "work-f1").unwrap()
    };
    fixture.write(&fixture.collect()).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);
    {
        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        assert!(cache_ref.unwrap().fence_index.is_some());
        assert!(
            !PersistFenceTarget::EngramWorkAuthority(Box::new(old_authority.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            PersistFenceTarget::EngramWorkAuthority(Box::new(updated_authority.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            PersistFenceTarget::EngramSourceSightingHistory(Box::new(sighting_added.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
    }

    // Invalidate fence_index directly -> keyed fence falls back to SQLite and
    // preserves exact positive and negative results.
    fixture.cache.metadata_units.as_mut().unwrap().fence_index = None;
    {
        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        assert!(
            !PersistFenceTarget::EngramWorkAuthority(Box::new(old_authority.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            PersistFenceTarget::EngramWorkAuthority(Box::new(updated_authority.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            PersistFenceTarget::EngramSourceSightingHistory(Box::new(sighting_added.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            !PersistFenceTarget::EngramSourceSightingHistory(Box::new(EngramSourceSightingOwner(
                json!({"sighting": "fence-absent"}),
            )))
            .is_already_durable_with_metadata(conn, cache_ref)
            .unwrap()
        );
    }

    // Foreign/same-connection version mismatch invalidates fence_metadata_version
    // and still returns exact results via SQLite fallback; next tick re-warms index.
    fixture
        .cache
        .metadata_units
        .as_mut()
        .unwrap()
        .fence_metadata_version = None;
    {
        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        assert!(
            PersistFenceTarget::EngramWorkAuthority(Box::new(updated_authority.clone()))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            !PersistFenceTarget::EngramWorkAuthority(Box::new(old_authority))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
    }
    fixture.inner.lock().unwrap().revision += 1;
    fixture.write(&fixture.collect()).unwrap();
    assert!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .fence_index
            .is_some()
    );

    // Full replacement of `engramWorkSourceRoots` while `engramWorkNamingHistory`
    // is omitted clears only the partitioned `roots` map and keeps indexed
    // `history` entries intact without SQLite fullscans.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.engram_work_source_roots.push(EngramWorkSourceRoot {
            store: store.clone(),
            work_id: "work-f1".to_owned(),
            short_ref: "w-f1".to_owned(),
            claim_id: "claim-f1".to_owned(),
            claim_fence: 1,
            generation: 1,
            root: fixture
                .root
                .path()
                .join("wt-f1")
                .to_string_lossy()
                .into_owned(),
            common_dir_key: fixture.root.path().to_string_lossy().into_owned(),
            named_by_session: "session-1".to_owned(),
            named_at: "2026-12-16T00:00:00Z".to_owned(),
        });
    }
    let root_add_delta = fixture.collect();
    assert!(
        root_add_delta
            .metadata
            .metadata_collection_is_omitted("engramWorkNamingHistory")
    );
    fixture.write(&root_add_delta).unwrap();
    let authority_with_root =
        EngramAuthorityImage::capture(&fixture.inner.lock().unwrap(), &store, "work-f1").unwrap();
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_source_roots
        .clear();
    let root_clear_delta = fixture.collect();
    assert!(
        root_clear_delta
            .metadata
            .metadata_collection_is_omitted("engramWorkNamingHistory")
    );
    fixture.write(&root_clear_delta).unwrap();
    {
        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        assert!(
            !PersistFenceTarget::EngramWorkAuthority(Box::new(authority_with_root))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert!(
            PersistFenceTarget::EngramWorkAuthority(Box::new(updated_authority))
                .is_already_durable_with_metadata(conn, cache_ref)
                .unwrap()
        );
        assert_eq!(
            TEST_METADATA_UNIT_QUERY_STATS
                .with(|cell| cell.get())
                .fullscan_steps,
            0
        );
    }
    assert_eq!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .retained_json_bytes(),
        0
    );
}

#[test]
fn stage2_compact_metadata_unit_cache_memoizes_obligation_reads_and_patches_release_audit() {
    let mut fixture = FenceFixture::new();
    let obligation_root = fixture.root.path().join("memo-obl");
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.path().join("authority.db"),
        project_id: "example/project".to_owned(),
    };
    let fixture_root = fixture.root.path().to_path_buf();
    let seed_audit = |id: &str, generation: u64, acknowledged: bool| EngramNamedRootReleaseAudit {
        id: id.to_owned(),
        selection: EngramWorkSourceRoot {
            store: store.clone(),
            work_id: format!("work-{id}"),
            short_ref: format!("w-{id}"),
            claim_id: format!("claim-{id}"),
            claim_fence: 1,
            generation,
            root: fixture_root.join(id).to_string_lossy().into_owned(),
            common_dir_key: fixture_root.to_string_lossy().into_owned(),
            named_by_session: "session-1".to_owned(),
            named_at: "2026-12-16T00:00:00Z".to_owned(),
        },
        route: EngramNamedRootReleaseRoute::Operator.label().to_owned(),
        reason: "cleanup".to_owned(),
        requested_by: Some("operator".to_owned()),
        own_requester_session: None,
        released_at: "2026-12-16T00:01:00Z".to_owned(),
        lifecycle: "completed".to_owned(),
        authority_owner: None,
        phase: None,
        acknowledged,
    };

    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .engram_session_obligations
            .entries
            .push(sample_stage2_obligation(&obligation_root, "obl-memo-1"));
        engram_named_root_record_release_locked(&mut inner, seed_audit("audit-1", 1, true));
        engram_named_root_record_release_locked(&mut inner, seed_audit("audit-2", 2, true));
    }
    fixture.write(&fixture.collect()).unwrap();

    // 1. Mutate only `engramSessionObligations.entries`: unchanged
    //    `/checkpointOperations` and `/schemaVersion` are each verified at most
    //    once across ledger diff, checkpoint-ops diff, and merge loop (not 3x).
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_session_obligations
        .entries[0]
        .id = "obl-memo-2".to_owned();
    let obl_delta = fixture.collect();
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    reset_test_checkpoint_write_cut_stats();
    fixture.write(&obl_delta).unwrap();
    let obl_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    assert_eq!(obl_query.fullscan_steps, 0);
    assert!(
        obl_query.rows_decoded <= 5 + 3,
        "memoized obligation write must PK-verify only O(1) eager scalar roots plus unchanged obligation keys at most once each: {obl_query:?}"
    );
    assert_eq!(test_checkpoint_write_cut_stats().index_builds, 0);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // 2. Routine release-audit append uses patched vec delta with zero sibling reads.
    {
        let mut inner = fixture.inner.lock().unwrap();
        engram_named_root_record_release_locked(&mut inner, seed_audit("audit-3", 3, false));
    }
    let append_delta = fixture.collect();
    assert!(
        append_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootReleaseAudit")
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&append_delta).unwrap();
    let append_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let append_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(append_write.entries_serialized, 1);
    assert_eq!(
        append_query.rows_decoded,
        5 + 1,
        "patched release-audit append must read only O(1) eager scalar roots and the array descriptor (zero sibling audits)"
    );
    assert_eq!(append_query.fullscan_steps, 0);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // 3. Routine release-audit acknowledgement updates only the single record
    //    (5 eager roots + 1 memoized array descriptor + 1 updated row for fence-index un-indexing).
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .engram_named_root_release_audit
            .find_mut(|record| record.id == "audit-3")
            .unwrap()
            .acknowledged = true;
    }
    let ack_delta = fixture.collect();
    assert!(
        ack_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootReleaseAudit")
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&ack_delta).unwrap();
    let ack_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let ack_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(ack_write.entries_serialized, 1);
    assert_eq!(
        ack_query.rows_decoded,
        5 + 2,
        "patched release-audit acknowledge must PK-read only O(1) eager roots, memoized descriptor, and the single updated row"
    );
    assert_eq!(ack_query.fullscan_steps, 0);
    stage2_c2_assert_sqlite_and_totals(&fixture);
}

#[test]
fn stage2_compact_metadata_unit_cache_test_run_cards_epoch_fence_omitted_delta() {
    let mut fixture = FenceFixture::new();
    let epoch = "2026-12-16T00:00:00Z".to_owned();
    *fixture.inner.lock().unwrap().test_run_cards_epoch = Some(epoch.clone());
    fixture.write(&fixture.collect()).unwrap();

    // Subsequent unrelated delta omits `testRunCardsEpoch`: `is_in_delta` must
    // not claim proof, while `is_already_durable_with_metadata` reads the root
    // row via primary key and acknowledges exact matches.
    fixture.inner.lock().unwrap().revision += 1;
    let omitted_delta = fixture.collect();
    assert!(
        omitted_delta
            .metadata
            .metadata_collection_is_omitted("testRunCardsEpoch")
    );
    assert!(
        !PersistFenceTarget::TestRunCardsEpoch(epoch.clone()).is_in_delta(&omitted_delta),
        "omitted testRunCardsEpoch delta must not report in-delta proof"
    );
    fixture.write(&omitted_delta).unwrap();

    let conn = fixture.cache.connection.as_ref().unwrap();
    let cache_ref = fixture.cache.metadata_units.as_ref();
    let root_descriptor_count = cache_ref
        .unwrap()
        .units
        .keys()
        .filter(|(_, item_key)| item_key.is_empty())
        .count();
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    assert!(
        PersistFenceTarget::TestRunCardsEpoch(epoch)
            .is_already_durable_with_metadata(conn, cache_ref)
            .unwrap(),
        "TestRunCardsEpoch fence must acknowledge already-durable epoch when omitted from later deltas"
    );
    let stats = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    assert_eq!(stats.fullscan_steps, 0);
    assert_eq!(stats.rows_decoded, root_descriptor_count + 1);
    assert!(
        !PersistFenceTarget::TestRunCardsEpoch("2026-12-16T00:00:01Z".to_owned())
            .is_already_durable_with_metadata(conn, cache_ref)
            .unwrap()
    );
}

#[test]
fn stage2_compact_metadata_unit_cache_release_audit_eviction_rebuilds_fence_without_reads() {
    let mut fixture = FenceFixture::new();
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.path().join("authority.db"),
        project_id: "example/project".to_owned(),
    };
    let fixture_root = fixture.root.path().to_path_buf();
    let make_audit = |index: usize, acknowledged: bool| {
        let id = format!("audit-{index:03}");
        EngramNamedRootReleaseAudit {
            id: id.clone(),
            selection: EngramWorkSourceRoot {
                store: store.clone(),
                work_id: format!("work-{id}"),
                short_ref: format!("w-{id}"),
                claim_id: format!("claim-{id}"),
                claim_fence: 1,
                generation: (index + 1) as u64,
                root: fixture_root.join(&id).to_string_lossy().into_owned(),
                common_dir_key: fixture_root.to_string_lossy().into_owned(),
                named_by_session: "session-1".to_owned(),
                named_at: "2026-12-16T00:00:00Z".to_owned(),
            },
            route: EngramNamedRootReleaseRoute::Operator.label().to_owned(),
            reason: "cleanup".to_owned(),
            requested_by: Some("operator".to_owned()),
            own_requester_session: None,
            released_at: "2026-12-16T00:01:00Z".to_owned(),
            lifecycle: "completed".to_owned(),
            authority_owner: None,
            phase: None,
            acknowledged,
        }
    };

    let evicted = make_audit(0, true);
    let kept = make_audit(1, true);
    {
        let mut inner = fixture.inner.lock().unwrap();
        for index in 0..ENGRAM_NAMED_ROOT_RELEASE_AUDIT_LIMIT {
            engram_named_root_record_release_locked(&mut inner, make_audit(index, true));
        }
    }
    fixture.write(&fixture.collect()).unwrap();

    // Appending one more record crosses the 256-record retention boundary,
    // evicting `audit-000` and shifting ordinals into a full replacement write.
    // Rebuilding the fence index directly from `desired` must perform zero
    // SQLite payload reads of replaced ordinals.
    let added = make_audit(ENGRAM_NAMED_ROOT_RELEASE_AUDIT_LIMIT, false);
    {
        let mut inner = fixture.inner.lock().unwrap();
        engram_named_root_record_release_locked(&mut inner, added.clone());
    }
    let eviction_delta = fixture.collect();
    assert!(
        !eviction_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootReleaseAudit"),
        "retention-boundary trim invalidates the vec patch cursor"
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    fixture.write(&eviction_delta).unwrap();
    let query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    assert_eq!(
        query.rows_decoded,
        5 + 1,
        "full replacement of release audit must PK-read only O(1) eager roots and unchanged array descriptor (zero of the 256 replaced entries): {query:?}"
    );
    assert_eq!(query.fullscan_steps, 0);
    assert!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .fence_index
            .is_some()
    );
    assert_eq!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .retained_json_bytes(),
        0
    );

    let conn = fixture.cache.connection.as_ref().unwrap();
    let cache_ref = fixture.cache.metadata_units.as_ref();
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    assert!(
        !PersistFenceTarget::EngramNamedRootRelease(Box::new(evicted))
            .is_already_durable_with_metadata(conn, cache_ref)
            .unwrap()
    );
    assert!(
        PersistFenceTarget::EngramNamedRootRelease(Box::new(kept))
            .is_already_durable_with_metadata(conn, cache_ref)
            .unwrap()
    );
    assert!(
        PersistFenceTarget::EngramNamedRootRelease(Box::new(added))
            .is_already_durable_with_metadata(conn, cache_ref)
            .unwrap()
    );
    assert_eq!(
        TEST_METADATA_UNIT_QUERY_STATS
            .with(|cell| cell.get())
            .fullscan_steps,
        0
    );
    stage2_c2_assert_sqlite_and_totals(&fixture);
}

#[test]
fn stage2_compact_metadata_unit_cache_index_absent_checkpoint_fallback_memoizes_reads() {
    let make_operation = |root: &FsPath, session: &str, id: &str| -> EngramCheckpointOperation {
        let connection = EngramConnectionConfig {
            binary_path: PathBuf::from("engram"),
            project_file: root.join(".engram-project"),
            home: root.to_path_buf(),
            project_root: root.to_path_buf(),
            actor_id: "historical-actor".into(),
            actor_context: None,
            session_id: session.into(),
        };
        let authority = EngramAuthorityStoreKey {
            database_path: root.join("historical-engram.sqlite"),
            project_id: "historical-project".into(),
        };
        let request = json!({
            "operation": "turn_checkpoint",
            "routing_token": "historical-token",
            "grant_id": "historical-grant",
            "next_intent": "wait",
            "idempotency_key": "historical-key",
            "observations": [{"original_report": "retained verbatim"}]
        });
        let original = json!({
            "id": id,
            "authority": "historical-authority",
            "connection": connection,
            "settings": {"authorityStoreKey": authority},
            "workBinding": null,
            "request": request,
            "dispatchGeneration": 0,
            "activeTurnGeneration": 0,
            "runtimeEpisode": "historical-episode",
            "checkpointOwnerGeneration": null
        });
        serde_json::from_value(json!({
            "original": original,
            "progress": {"state": "possibly_sent"},
            "protection": {
                "id": id,
                "projectId": "historical-local-project",
                "authority": authority,
                "authorityConfirmed": true,
                "connection": connection,
                "externalRef": format!("termal:session:{session}"),
                "localSessionId": session,
                "ownerGeneration": 0,
                "promptId": null,
                "routingToken": "historical-token",
                "grantId": "historical-grant",
                "kind": "existing_checkpoint",
                "phase": "sent",
                "basis": "existing_checkpoint",
                "reasonCode": "original_checkpoint_unknown",
                "frozenRequest": original,
                "settlementEvidence": null
            },
            "attempts": [{
                "id": id,
                "predecessor": null,
                "dispatchGeneration": 0,
                "activeTurnGeneration": 0,
                "runtimeEpisode": "historical-episode",
                "queuedPromptId": null,
                "queuedFingerprint": null,
                "result": {"result": "unknown", "code": "transport_error"}
            }]
        }))
        .unwrap()
    };

    with_test_metadata_unit_tag_override(0x4455_6677_8899_aabb, || {
        let mut fixture = FenceFixture::new();
        let obligation_root = fixture.root.path().join("cp-fallback");
        let op_before = make_operation(&obligation_root, "session-cp-1", "cp-op-1111");
        let op_after = make_operation(&obligation_root, "session-cp-1", "cp-op-9999");
        {
            let mut inner = fixture.inner.lock().unwrap();
            inner
                .engram_session_obligations
                .entries
                .push(sample_stage2_obligation(&obligation_root, "obl-fb-1"));
            inner
                .engram_session_obligations
                .checkpoint_operations
                .push(op_before);
        }
        // Cold initial write persists the ledger.
        fixture.write(&fixture.collect()).unwrap();

        // Simulate restart followed by an unrelated cold no-mirror commit: the
        // warm cache has a validated ledger (`Current`) with `checkpoint_index == None`.
        fixture.cache.metadata_units = None;
        fixture.inner.lock().unwrap().revision += 1;
        fixture.write(&fixture.collect()).unwrap();
        let cached = fixture.cache.metadata_units.as_ref().unwrap();
        assert!(
            cached.checkpoint_index.is_none(),
            "cold unchanged no-mirror commit must keep checkpoint_index deferred"
        );
        let prev_obligation_units = cached
            .units
            .range(("engramSessionObligations".to_owned(), String::new())..)
            .take_while(|((field, _), _)| field == "engramSessionObligations")
            .count();
        assert!(prev_obligation_units >= 4);
        let ops_key = (
            "engramSessionObligations".to_owned(),
            "/checkpointOperations".to_owned(),
        );
        let prev_ops_summary = cached.units[&ops_key];

        // Make an equal-length change under the forced tag override so
        // `/checkpointOperations` triggers a summary collision while sibling
        // units remain unchanged.
        fixture
            .inner
            .lock()
            .unwrap()
            .engram_session_obligations
            .checkpoint_operations = vec![op_after];
        let delta = fixture.collect();
        let projected_ops_json = serde_json::to_string(
            &delta
                .metadata
                .engram_session_obligations
                .checkpoint_operations,
        )
        .unwrap();
        let next_ops_summary = PersistMetadataUnitSummary::from_unit(
            &ops_key,
            &("entry".to_owned(), projected_ops_json),
        );
        assert_eq!(
            prev_ops_summary, next_ops_summary,
            "fixture must exercise an equal-length forced tag collision on /checkpointOperations"
        );

        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        fixture.write(&delta).unwrap();
        let query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
        assert_eq!(query.fullscan_steps, 0);
        assert!(
            query.rows_decoded <= 5 + prev_obligation_units,
            "index-absent checkpoint fallback and merge must read O(1) eager roots and each previous obligation row at most once: decoded={} units={prev_obligation_units}",
            query.rows_decoded
        );

        let next_index = fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .checkpoint_index
            .as_ref()
            .expect("changed checkpoint operations must populate checkpoint_index");
        assert!(next_index.contains_key("cp-op-9999"));
        assert!(!next_index.contains_key("cp-op-1111"));
        stage2_c2_assert_sqlite_and_totals(&fixture);
    });
}

#[test]
fn stage2_compact_metadata_unit_cache_patches_named_root_journal_and_preserves_noop_compaction() {
    let mut fixture = FenceFixture::new();
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.path().join("authority.db"),
        project_id: "example/project".to_owned(),
    };
    let fixture_root = fixture.root.path().to_path_buf();
    let make_event =
        |work_id: &str, claim_id: &str, generation: u64, reporter: &str| EngramNamedRootEvent {
            root: EngramWorkSourceRoot {
                store: store.clone(),
                work_id: work_id.to_owned(),
                short_ref: format!("w-{claim_id}"),
                claim_id: claim_id.to_owned(),
                claim_fence: 1,
                generation,
                root: fixture_root.join(claim_id).to_string_lossy().into_owned(),
                common_dir_key: fixture_root.to_string_lossy().into_owned(),
                named_by_session: reporter.to_owned(),
                named_at: "2026-12-16T00:00:00Z".to_owned(),
            },
            reporter: reporter.to_owned(),
            kind: EngramNamedRootKind::Bound,
            end_reason: None,
        };
    let make_journal =
        |work_id: &str, claim_id: &str, generation: u64, reporter: &str| EngramNamedRootJournal {
            store: store.clone(),
            claim_id: claim_id.to_owned(),
            read_binding: None,
            confirmed: None,
            pending: Some(make_event(work_id, claim_id, generation, reporter)),
            obsolete: false,
            retirement: None,
            reconciliation: None,
        };

    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .engram_named_root_journal
            .push(make_journal("work-j0", "claim-j0", 1, "session-1"));
        inner.engram_named_root_journal.push(make_journal(
            "work-j1-aa",
            "claim-j1",
            2,
            "session-1",
        ));
        inner
            .engram_named_root_journal
            .push(make_journal("work-j2", "claim-j2", 3, "session-1"));
    }
    fixture.write(&fixture.collect()).unwrap();

    // 1. Point edit on index 1 followed by a no-op compaction (all 3 retained):
    //    no-op compaction must preserve vector, stamp, cursor, and earlier dirty
    //    indices; the warm write must encode only index 1 and read zero sibling
    //    journal payloads (`j0`, `j2`).
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.engram_named_root_journal[1]
            .pending
            .as_mut()
            .unwrap()
            .reporter = "session-2".to_owned();
        let census = engram_compact_root_journal_with_census(&mut inner).unwrap();
        assert_eq!(census.entries, 3);
        assert_eq!(census.retained, 3);
    }
    let edit_delta = fixture.collect();
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&edit_delta).unwrap();
    let edit_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let edit_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert!(
        edit_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootJournal"),
        "point edit + no-op compaction must emit patched journal delta (R4 baseline: rows_decoded={}, entries_serialized={})",
        edit_query.rows_decoded,
        edit_write.entries_serialized
    );
    assert_eq!(
        edit_write.entries_serialized, 1,
        "point edit must encode only the single dirty journal entry"
    );
    assert_eq!(
        edit_query.rows_decoded,
        5 + 2,
        "point edit must read only 5 O(1) eager roots + 1 descriptor + 1 old edited row (zero sibling journal reads): {edit_query:?}"
    );
    assert_eq!(edit_query.fullscan_steps, 0);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // 2. Routine append + no-op compaction encodes only the appended entry and
    //    reads zero sibling journal rows.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .engram_named_root_journal
            .push(make_journal("work-j3", "claim-j3", 4, "session-1"));
        let census = engram_compact_root_journal_with_census(&mut inner).unwrap();
        assert_eq!(census.entries, 4);
    }
    let append_delta = fixture.collect();
    assert!(
        append_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootJournal")
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&append_delta).unwrap();
    let append_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let append_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(append_write.entries_serialized, 1);
    assert_eq!(
        append_query.rows_decoded,
        5 + 1,
        "patched journal append must read only 5 eager roots + 1 array descriptor (zero sibling journal reads): {append_query:?}"
    );
    assert_eq!(append_query.fullscan_steps, 0);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // 3. Same-length point edit changing `work_id` under forced identical tag:
    //    must detect exact byte change, encode 1 row, read 0 sibling rows, and
    //    update `fence_index` (removing old `work-j1-aa`, indexing `work-j1-bb`).
    with_test_metadata_unit_tag_override(0x7788_99aa_bbcc_ddee, || {
        fixture.cache.metadata_units = None;
        fixture.inner.lock().unwrap().revision += 1;
        fixture.write(&fixture.collect()).unwrap();

        let key = (
            "engramNamedRootJournal".to_owned(),
            "/00000000000000000001".to_owned(),
        );
        let prev_summary = fixture.cache.metadata_units.as_ref().unwrap().units[&key];
        {
            let mut inner = fixture.inner.lock().unwrap();
            inner.engram_named_root_journal[1]
                .pending
                .as_mut()
                .unwrap()
                .root
                .work_id = "work-j1-bb".to_owned();
        }
        let eq_delta = fixture.collect();
        assert!(
            eq_delta
                .metadata
                .metadata_collection_is_patched("engramNamedRootJournal")
        );
        let desired_units = project_metadata_units_with_patches(&eq_delta.metadata)
            .unwrap()
            .0;
        let next_summary = PersistMetadataUnitSummary::from_unit(&key, &desired_units[&key]);
        assert_eq!(
            prev_summary, next_summary,
            "fixture must exercise an exact same-length forced tag collision on journal entry"
        );
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
        fixture.write(&eq_delta).unwrap();
        let eq_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
        let eq_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
        assert_eq!(eq_write.entries_serialized, 1);
        assert_eq!(
            eq_query.rows_decoded,
            5 + 2,
            "same-length forced-tag journal edit must memoize the single changed row across equality check and fence update: {eq_query:?}"
        );
        assert_eq!(eq_query.fullscan_steps, 0);

        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        let read_tx = conn.unchecked_transaction().unwrap();
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        let old_work = read_keyed_fence_metadata(
            &read_tx,
            cache_ref,
            &["engramNamedRootJournal"],
            PersistFenceMetadataKey::Work(&store, "work-j1-aa"),
        )
        .unwrap()
        .unwrap();
        let new_work = read_keyed_fence_metadata(
            &read_tx,
            cache_ref,
            &["engramNamedRootJournal"],
            PersistFenceMetadataKey::Work(&store, "work-j1-bb"),
        )
        .unwrap()
        .unwrap();
        assert!(old_work.engram_named_root_journal.is_empty());
        assert_eq!(new_work.engram_named_root_journal.len(), 1);
        assert_eq!(new_work.engram_named_root_journal[0].claim_id, "claim-j1");
        assert_eq!(
            TEST_METADATA_UNIT_QUERY_STATS
                .with(|cell| cell.get())
                .fullscan_steps,
            0
        );
        read_tx.rollback().unwrap();
        stage2_c2_assert_sqlite_and_totals(&fixture);
    });

    // Re-warm cache with production tags after the forced-tag override block so
    // Step 4 exercises the real production warm-cache path.
    fixture.cache.metadata_units = None;
    fixture.inner.lock().unwrap().revision += 1;
    fixture.write(&fixture.collect()).unwrap();

    // 4. Actual compaction removal shifts ordinals 1..=3 -> 0..=2 and truncates
    //    the tail; keyed fence, totals, and cold reopen match exact state.
    {
        let mut inner = fixture.inner.lock().unwrap();
        let j0 = &mut inner.engram_named_root_journal[0];
        j0.pending = None;
        j0.obsolete = true;
        j0.retirement = Some(EngramRootRetirement::Unbound);
        let census = engram_compact_root_journal_with_census(&mut inner).unwrap();
        assert_eq!(census.entries, 3);
        assert_eq!(census.retained, 3);
    }
    let compact_delta = fixture.collect();
    assert!(
        !compact_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootJournal"),
        "actual journal compaction removal falls back to full replacement"
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    fixture.write(&compact_delta).unwrap();
    let compact_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    assert_eq!(compact_query.fullscan_steps, 0);
    assert_eq!(
        compact_query.rows_decoded, 5,
        "actual journal compaction shifts ordinals and rebuilds fence index from desired with only O(1) eager scalar root reads: {compact_query:?}"
    );
    assert_eq!(
        fixture
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .retained_json_bytes(),
        0
    );
    {
        let conn = fixture.cache.connection.as_ref().unwrap();
        let cache_ref = fixture.cache.metadata_units.as_ref();
        let read_tx = conn.unchecked_transaction().unwrap();
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        let removed_work = read_keyed_fence_metadata(
            &read_tx,
            cache_ref,
            &["engramNamedRootJournal"],
            PersistFenceMetadataKey::Work(&store, "work-j0"),
        )
        .unwrap()
        .unwrap();
        let shifted_work = read_keyed_fence_metadata(
            &read_tx,
            cache_ref,
            &["engramNamedRootJournal"],
            PersistFenceMetadataKey::Work(&store, "work-j3"),
        )
        .unwrap()
        .unwrap();
        assert!(removed_work.engram_named_root_journal.is_empty());
        assert_eq!(shifted_work.engram_named_root_journal.len(), 1);
        assert_eq!(
            shifted_work.engram_named_root_journal[0].claim_id,
            "claim-j3"
        );
        assert_eq!(
            TEST_METADATA_UNIT_QUERY_STATS
                .with(|cell| cell.get())
                .fullscan_steps,
            0
        );
        read_tx.rollback().unwrap();
    }
    // 5. Production retirement helpers (`engram_settle_refused_run_journals_locked`
    //    and `engram_named_root_retire_claim_journal_locked`) must keep the journal
    //    omitted on non-matching calls and patched (1 serialized row, 0 sibling reads)
    //    when retiring a single entry.
    let binding_j2 = EngramControlWorkBinding {
        root_execution_id: "root-exec-j2".to_owned(),
        work_id: "work-j2".to_owned(),
        run_id: "run-j2".to_owned(),
        work_revision: 1,
        claim_id: "claim-j2".to_owned(),
        claim_fence: 1,
    };
    let missing_binding = EngramControlWorkBinding {
        root_execution_id: "root-exec-missing".to_owned(),
        work_id: "work-missing".to_owned(),
        run_id: "run-missing".to_owned(),
        work_revision: 1,
        claim_id: "claim-missing".to_owned(),
        claim_fence: 1,
    };
    let root_j3 = {
        let mut inner = fixture.inner.lock().unwrap();
        // Attach `read_binding` to `j2` (index 1 after compaction) and settle `j3`
        // (index 2) so it is eligible for automatic claim retirement.
        inner.engram_named_root_journal[1].read_binding = Some(binding_j2.clone());
        let root_j3 = inner.engram_named_root_journal[2]
            .pending
            .take()
            .unwrap()
            .root;
        root_j3
    };
    fixture.write(&fixture.collect()).unwrap();

    // 5a. Non-matching calls must not dirty or invalidate the journal cursor.
    {
        let mut inner = fixture.inner.lock().unwrap();
        let mut missing_root = root_j3.clone();
        missing_root.claim_id = "claim-missing".to_owned();
        engram_named_root_retire_claim_journal_locked(
            &mut inner,
            &missing_root,
            EngramRootRetirement::Unbound,
        );
        engram_settle_refused_run_journals_locked(
            &mut inner,
            &store,
            &missing_binding,
            EngramNamedRootReadRefusal::ClaimNotCurrentForRun,
            "session-2",
        );
        inner.revision += 1;
    }
    let noop_retire_delta = fixture.collect();
    assert!(
        noop_retire_delta
            .metadata
            .metadata_collection_is_omitted("engramNamedRootJournal"),
        "non-matching production retirement helpers must not dirty or invalidate engramNamedRootJournal"
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    fixture.write(&noop_retire_delta).unwrap();
    let noop_retire_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    assert_eq!(noop_retire_query.rows_decoded, 5);
    assert_eq!(noop_retire_query.fullscan_steps, 0);

    // 5b. `engram_settle_refused_run_journals_locked` matching only `j2` emits a
    //     1-entry patched delta with zero sibling journal reads.
    {
        let mut inner = fixture.inner.lock().unwrap();
        engram_settle_refused_run_journals_locked(
            &mut inner,
            &store,
            &binding_j2,
            EngramNamedRootReadRefusal::ClaimNotCurrentForRun,
            "session-2",
        );
    }
    let settle_delta = fixture.collect();
    assert!(
        settle_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootJournal"),
        "engram_settle_refused_run_journals_locked must preserve sparse journal patching"
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&settle_delta).unwrap();
    let settle_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let settle_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(settle_write.entries_serialized, 1);
    assert_eq!(settle_query.rows_decoded, 5 + 2);
    assert_eq!(settle_query.fullscan_steps, 0);
    assert!(
        fixture.inner.lock().unwrap().engram_named_root_journal[1]
            .pending
            .is_none()
    );
    assert!(fixture.inner.lock().unwrap().engram_named_root_journal[1].obsolete);

    // 5c. `engram_named_root_retire_claim_journal_locked` matching only `j3` emits
    //     a 1-entry patched delta with zero sibling journal reads.
    {
        let mut inner = fixture.inner.lock().unwrap();
        engram_named_root_retire_claim_journal_locked(
            &mut inner,
            &root_j3,
            EngramRootRetirement::Unbound,
        );
    }
    let retire_delta = fixture.collect();
    assert!(
        retire_delta
            .metadata
            .metadata_collection_is_patched("engramNamedRootJournal"),
        "engram_named_root_retire_claim_journal_locked must preserve sparse journal patching"
    );
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&retire_delta).unwrap();
    let retire_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let retire_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(retire_write.entries_serialized, 1);
    assert_eq!(retire_query.rows_decoded, 5 + 2);
    assert_eq!(retire_query.fullscan_steps, 0);
    assert!(fixture.inner.lock().unwrap().engram_named_root_journal[2].obsolete);

    stage2_c2_assert_sqlite_and_totals(&fixture);
    let reloaded = stage2_compact_reload_sqlite(&fixture);
    assert_eq!(
        *reloaded.engram_named_root_journal,
        *fixture.inner.lock().unwrap().engram_named_root_journal
    );
}
