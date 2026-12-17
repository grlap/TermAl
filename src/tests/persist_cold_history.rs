//! Deterministic focused proof suite for the Phase 1 cold-history SQLite
//! storage/index and bounded resident/off-lock-merge layer.

use super::*;
use crate::engram::host_adapter::{
    EngramAuthorityStoreKey, EngramControlWorkBinding, EngramExecutionOutcome,
    EngramExecutionSourceBasis,
};
use crate::engram::named_root::{
    ENGRAM_NAMING_HISTORY_EPOCH, EngramAcknowledgedRootBinding, EngramAuthorityPhase,
    EngramAuthorityProof, EngramAuthorityTransition, EngramNamedRootKind, EngramNamedRootReadFeed,
    EngramNamedRootReadPosition, EngramNamedRootReadResponse, EngramNamedRootReadRun,
    EngramNamedRootState, EngramNamingFrontier, EngramWorkNamingHistory,
};
use crate::engram::source::{EngramSourceSightingOwner, EngramWorkSourceRoot};
use crate::federation::registry::FederationHostIdentity;
use crate::mailbox_relay::MailboxRelayPrincipal;
use crate::mailbox_test_request::{
    MailboxTestCapturedTarget, MailboxTestInputUse, MailboxTestMode, MailboxTestPayload,
    MailboxTestPurpose, MailboxTestTarget, TestRunCausalRequest,
};
use crate::persist::cold_history::extract::{
    ColdHistoryField, ColdHistoryIndexFamily, ColdHistoryQuery, canonical_sighting_value_tag,
    encode_path_components_key, encode_path_prefix_kind,
};
use crate::persist::cold_history::resident::{
    ColdHistoryBudget, ColdHistoryError, ColdHistoryOffLockHookPhase, ColdHistoryPersistCapture,
    ColdHistoryPinKind, ColdHistoryRow, ColdHistorySharedStore,
};
use crate::persist::cold_history::sqlite_index::{
    COLD_HISTORY_INDEX_VERSION_KEY, ColdHistoryIndexStatus, ColdHistoryIndexUnavailable,
    ColdHistoryRebuildPinHints, ColdHistoryRebuildReason, SQL_PAGE_DISTINCT_TUPLES_AFTER,
    SQL_PAGE_FAMILY_ENTRIES_AFTER, SQL_PAGE_FIELD_KEYS, SQL_PAGE_INDEX_KEYS, SQL_PK_READ_UNIT,
    SQL_REVERSE_DELETE_MEMBERSHIPS, SQL_REVERSE_SELECT_MEMBERSHIPS, cold_history_index_status,
    ensure_cold_history_index_in_tx, explain_query_plan, find_sighting_exact_indexed,
    find_sighting_exact_streaming, read_field_header_total, read_unit_by_pk,
    reset_test_cold_history_sqlite_stats, test_cold_history_sqlite_stats,
};
use crate::persist::{
    PersistMetadataCapture, PersistMetadataCollectionCapture, PersistMetadataUnitCache,
    PersistMetadataWriteCache, SqlitePersistConnectionCache, ensure_sqlite_state_schema,
    metadata_unit_generation, open_sqlite_state_connection_unconfigured,
    open_sqlite_state_read_connection, persist_delta_via_cache, write_metadata_units_with_patches,
};
use crate::test_run::{
    TestRunCausalBinding, TestRunCheckBucket, TestRunCommandObservation, TestRunCompacted,
    TestRunCompactedStore, TestRunEvidenceAssociation, TestRunLifecycleKey,
    TestRunNativeCompletionPhase, TestRunNativeCompletionRefusal,
    TestRunNativeCompletionRefusalCode, TestRunNativeOrigin, TestRunObservationStore,
    TestRunObservedArtifact, TestRunPreset, TestRunRegistration, TestRunRegistrationStore,
    TestRunRuntimeToolBucket, TestRunState,
};
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};

fn wait_for_rendezvous(rx: &mpsc::Receiver<()>, label: &str) {
    rx.recv_timeout(crate::tests::phase_sync::DEADLOCK_GUARD)
        .unwrap_or_else(|err| panic!("deadlock guard fired waiting for {label}: {err}"));
}

fn sample_store(root: &Path, db_name: &str, project_id: &str) -> EngramAuthorityStoreKey {
    EngramAuthorityStoreKey {
        database_path: root.join(db_name),
        project_id: project_id.to_owned(),
    }
}

fn sample_binding(work_id: &str, run_id: &str, claim_id: &str) -> EngramControlWorkBinding {
    EngramControlWorkBinding {
        work_id: work_id.to_owned(),
        work_revision: 1,
        run_id: run_id.to_owned(),
        root_execution_id: format!("root-exec-{run_id}"),
        claim_id: claim_id.to_owned(),
        claim_fence: 1,
    }
}

fn sample_registration(
    run_id: &str,
    project_id: &str,
    root: &Path,
    settled: bool,
    plain_writer_root: Option<&str>,
    causal_msg: Option<&str>,
) -> TestRunRegistration {
    let mut reg = TestRunRegistration {
        run_id: run_id.to_owned(),
        native_origin: None,
        causal_binding: None,
        typed_launch_admitted: false,
        pending_plain_writer: Default::default(),
        native_completion: None,
        native_completion_refusal: settled.then(|| {
            TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::NativeCompletion,
                TestRunNativeCompletionRefusalCode::NativeOriginMissing,
                &[],
            )
        }),
        source_owner: None,
        project_id: Some(project_id.to_owned()),
        run_directory: root
            .join(format!("run-{run_id}"))
            .to_string_lossy()
            .into_owned(),
        locator_identity: None,
        worktree: root.to_string_lossy().into_owned(),
        request_identity: format!("req-{run_id}"),
        initiating_session_id: "session-owner-1".to_owned(),
        owning_session_id: "session-owner-1".to_owned(),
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
        validated_unbound: false,
        monitoring_interrupted_at: Some("2026-12-17T00:00:01Z".to_owned()),
        verification_record: None,
        retired_check_disposition: None,
        settlement_notice_undelivered: false,
    };
    if let Some(writer_root) = plain_writer_root {
        reg.pending_plain_writer = serde_json::from_value(json!(writer_root)).unwrap();
    }
    if let Some(msg_id) = causal_msg {
        let requester = MailboxRelayPrincipal {
            host: FederationHostIdentity {
                host_id: "11111111-1111-4111-8111-111111111111".to_owned(),
                host_generation: 1,
            },
            store_id: "22222222-2222-4222-8222-222222222222".to_owned(),
            native_session_id: "session-req".to_owned(),
            native_creation_id: "33333333-3333-4333-8333-333333333333".to_owned(),
        };
        let runner = MailboxRelayPrincipal {
            host: FederationHostIdentity {
                host_id: "44444444-4444-4444-8444-444444444444".to_owned(),
                host_generation: 1,
            },
            store_id: "55555555-5555-4555-8555-555555555555".to_owned(),
            native_session_id: "session-runner".to_owned(),
            native_creation_id: "66666666-6666-4666-8666-666666666666".to_owned(),
        };
        reg.native_origin = Some(TestRunNativeOrigin {
            causal_request: Some(TestRunCausalRequest {
                request_message_id: msg_id.to_owned(),
                canonical_message_id: msg_id.to_owned(),
                request_send_key: format!("send-{run_id}"),
                payload: MailboxTestPayload {
                    schema_version: 1,
                    mode: MailboxTestMode::Focused,
                    request_send_key: format!("send-{run_id}"),
                    requester,
                    recipient: Some(runner.clone()),
                    targets: vec![MailboxTestCapturedTarget {
                        target: MailboxTestTarget {
                            work_ref: "work-example".into(),
                            r#use: MailboxTestInputUse::CommittedInput {
                                expected_commit: "a".repeat(40),
                                purpose: MailboxTestPurpose::Verification,
                            },
                        },
                        association: None,
                        uncredited_reason: Some("producer_unsupported".into()),
                    }],
                },
                runner,
            }),
            host: FederationHostIdentity {
                host_id: "44444444-4444-4444-8444-444444444444".to_owned(),
                host_generation: 1,
            },
            native_session_id: "session-runner".to_owned(),
            native_creation_id: "66666666-6666-4666-8666-666666666666".to_owned(),
            project_id: project_id.to_owned(),
            project_scope: None,
        });
        reg.causal_binding = Some(TestRunCausalBinding::SelectedLaunch {
            execution_id: format!("exec-causal-{run_id}"),
            process_identity: None,
        });
    }
    reg
}

fn sample_observation(
    root: &Path,
    execution_id: &str,
    summary_run_id: &str,
    artifact_run_id: Option<&str>,
    project_id: Option<&str>,
    owner_session_id: Option<&str>,
    grant_identity: Option<&str>,
    runtime_identity: Option<&str>,
    tool_identity: &str,
    ended: bool,
    associations: Vec<TestRunEvidenceAssociation>,
) -> TestRunCommandObservation {
    let state = test_app_state();
    let seeded_project = state
        .create_project(CreateProjectRequest {
            name: Some(format!("Obs-{execution_id}")),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap()
        .project_id;
    let session_id = create_test_project_session(&state, Agent::Codex, &seeded_project, root);
    state.note_engram_command_started(
        &session_id,
        &EngramObservationProvenance::Ambient,
        execution_id,
        Some("cargo test"),
        Some(&root.to_string_lossy()),
    );
    let mut obs = state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .next()
        .unwrap()
        .clone();
    obs.execution_id = execution_id.to_owned();
    obs.summary.run_id = summary_run_id.to_owned();
    obs.summary.project_id = project_id.map(str::to_owned);
    obs.summary.owner_session_id = owner_session_id.map(str::to_owned);
    obs.summary.state = if ended {
        TestRunState::Passed
    } else {
        TestRunState::Running
    };
    obs.summary.ended_at = ended.then(|| "2026-12-17T00:00:05Z".to_owned());
    obs.summary.exit_code = ended.then_some(0);
    obs.grant_identity = grant_identity.map(str::to_owned);
    obs.runtime_identity = runtime_identity.map(str::to_owned);
    obs.tool_identity = tool_identity.to_owned();
    obs.artifact = artifact_run_id.map(|run_id| TestRunObservedArtifact {
        run_id: run_id.to_owned(),
        run_directory: root
            .join(format!("art-{run_id}"))
            .to_string_lossy()
            .into_owned(),
        request_identity: Some(format!("req-{run_id}")),
        terminal_digest: None,
    });
    obs.evidence = associations;
    obs
}

fn sample_evidence_association(
    store: &EngramAuthorityStoreKey,
    work_id: &str,
    run_id: &str,
    claim_id: &str,
    producer_observation_id: &str,
) -> TestRunEvidenceAssociation {
    TestRunEvidenceAssociation {
        store: store.clone(),
        binding: sample_binding(work_id, run_id, claim_id),
        source_basis: EngramExecutionSourceBasis {
            workspace_id: "/repo".to_owned(),
            source_revision: String::new(),
            source_id: None,
            source_root_generation: None,
            source_root_state: None,
        },
        producer_observation_id: producer_observation_id.to_owned(),
        action_fingerprint: format!("fp-{producer_observation_id}"),
        reported_outcome: EngramExecutionOutcome::Succeeded,
        verification_record_id: None,
        checkpoint_id: None,
        confirmed_cursor: None,
        lifecycle_read: None,
    }
}

fn sample_compacted(
    run_id: &str,
    reg: Option<TestRunRegistration>,
    observations: Vec<TestRunCommandObservation>,
    template_obs: &TestRunCommandObservation,
) -> TestRunCompacted {
    let mut summary = template_obs.summary.clone();
    summary.run_id = run_id.to_owned();
    summary.state = TestRunState::Passed;
    summary.ended_at = Some("2026-12-17T00:00:05Z".to_owned());
    TestRunCompacted {
        compacted: true,
        request_identity: Some(format!("req-{run_id}")),
        summary,
        registration: reg,
        observations,
        request_stamp: None,
        results_stamp: None,
        reason: "compacted".to_owned(),
        artifact_conflict: false,
        artifact_unavailable: true,
    }
}

fn sample_naming_history(
    store: &EngramAuthorityStoreKey,
    work_id: &str,
    run_id: &str,
    claim_id: &str,
    revision: u64,
    settled: bool,
) -> EngramWorkNamingHistory {
    let binding = sample_binding(work_id, run_id, claim_id);
    let pos = EngramNamedRootReadPosition {
        feed: EngramNamedRootReadFeed {
            kind: "run_execution".to_owned(),
            id: run_id.to_owned(),
        },
        position: 5,
    };
    let read = EngramNamedRootReadResponse {
        project_id: store.project_id.clone(),
        work_id: work_id.to_owned(),
        root_execution_id: binding.root_execution_id.clone(),
        run_id: run_id.to_owned(),
        claim_id: claim_id.to_owned(),
        run: EngramNamedRootReadRun {
            state: "active".to_owned(),
            generation: 1,
        },
        named_root: EngramNamedRootState::None,
        latest_event: None,
        read_cut: pos.clone(),
        claim: None,
    };
    EngramWorkNamingHistory {
        store: store.clone(),
        work_id: work_id.to_owned(),
        acknowledged_root_binding: Some(EngramAcknowledgedRootBinding {
            selection: EngramWorkSourceRoot {
                store: store.clone(),
                work_id: work_id.to_owned(),
                short_ref: work_id.to_owned(),
                claim_id: claim_id.to_owned(),
                claim_fence: 1,
                root: "/repo/.tmp/wt-sample".to_owned(),
                common_dir_key: "/repo/.git".to_owned(),
                named_by_session: "session-owner-1".to_owned(),
                generation: revision,
                named_at: "2026-12-17T00:00:00Z".to_owned(),
            },
            binding: binding.clone(),
            session_id: Some("session-owner-1".to_owned()),
        }),
        revision,
        known_generation: revision,
        epoch: ENGRAM_NAMING_HISTORY_EPOCH,
        frontier: Some(EngramNamingFrontier {
            run_id: run_id.to_owned(),
            run_generation: 1,
            claim_id: claim_id.to_owned(),
            event_id: format!("evt-{run_id}"),
            position: pos,
            workspace_id: "/repo/.tmp/wt-sample".to_owned(),
            root_generation: revision as i64,
            named_at: "2026-12-17T00:00:00Z".to_owned(),
            kind: EngramNamedRootKind::Bound,
        }),
        owner_version: revision,
        transition: Some(EngramAuthorityTransition {
            id: format!("tr-{run_id}"),
            version: revision,
            binding: binding.clone(),
            phase: if settled {
                EngramAuthorityPhase::Published
            } else {
                EngramAuthorityPhase::Prepared
            },
        }),
        unresolved_runs: if settled {
            Vec::new()
        } else {
            vec![binding.clone()]
        },
        retired_runs: Vec::new(),
        proofs: vec![EngramAuthorityProof { binding, read }],
        recovery_reason: None,
        retirements: Vec::new(),
    }
}

fn init_sqlite_state_and_mutex(db_path: &Path) -> StateMutex<StateInner> {
    let conn = open_sqlite_state_connection_unconfigured(db_path).unwrap();
    ensure_sqlite_state_schema(&conn).unwrap();
    let inner = StateInner::new();
    inner.metadata_predecessor.store(
        metadata_unit_generation(&conn).unwrap(),
        std::sync::atomic::Ordering::Release,
    );
    StateMutex::new(inner)
}

fn persist_state_mutex_delta(
    cache: &mut SqlitePersistConnectionCache,
    db_path: &Path,
    inner: &StateMutex<StateInner>,
) {
    let delta = collect_persist_delta_from_shared_state(inner, 0);
    persist_delta_via_cache(cache, db_path, &delta).unwrap();
}

fn write_cold_history_capture_to_sqlite(
    db_path: &Path,
    capture: &ColdHistoryPersistCapture,
    full_save: bool,
    mut cache: Option<&mut Option<PersistMetadataUnitCache>>,
    use_live_predecessor: bool,
) -> Result<u64> {
    let mut conn = open_sqlite_state_connection_unconfigured(db_path)?;
    let tx = conn.transaction()?;
    let predecessor = if use_live_predecessor {
        metadata_unit_generation(&tx)?
    } else {
        capture.captured_durable_generation
    };
    let known = Arc::new(std::sync::atomic::AtomicU64::new(predecessor));
    let mut meta_capture = PersistMetadataCapture::new(known);
    let mut omitted = BTreeSet::new();
    for field in &capture.omitted_fields {
        omitted.insert(field.as_str());
    }
    for field in [
        "federation",
        "codex",
        "preferences",
        "projects",
        "engramRetiredWorkAuthorityGrants",
        "engramWorkSourceRoots",
        "engramNamedRootJournal",
        "engramNamedRootReleaseAudit",
        "engramSessionObligations",
        "engramImportReconciliation",
        "pendingCoordinationScopeDeletions",
        "pendingResponseBoardProjectDetachments",
        "ignoredDiscoveredCodexThreadIds",
        "orchestratorInstances",
        "delegationWaits",
        "testRunCardsEpoch",
        "testRunCards",
        "testRunWaits",
        "remoteTestRunFacts",
        "workspaceLayouts",
    ] {
        omitted.insert(field);
    }
    let adopted_obligations = Arc::new(crate::persist::read_metadata_units_for_field(
        &tx,
        "engramSessionObligations",
    )?);
    meta_capture.collections = Some(PersistMetadataCollectionCapture {
        watermarks: Default::default(),
        selected: Default::default(),
        selected_cursors: Default::default(),
        omitted,
        patches: capture.patches.clone(),
        image_stamps: Default::default(),
        adopted_obligation_units: Some(adopted_obligations),
    });

    let write_cache = if full_save {
        None
    } else {
        cache
            .as_deref_mut()
            .and_then(Option::take)
            .map(PersistMetadataWriteCache::Current)
    };

    let mut units = capture.units.clone();
    for (field, kind, val) in [
        ("revision", "value", "0"),
        ("nextSessionNumber", "value", "1"),
        ("nextMessageNumber", "value", "1"),
        ("engramSourceRootGeneration", "value", "0"),
        ("sessions", "array", "0"),
    ] {
        units
            .entry((field.to_owned(), String::new()))
            .or_insert_with(|| (kind.to_owned(), val.to_owned()));
    }

    let written = write_metadata_units_with_patches(
        &tx,
        units,
        Some(&capture.patches),
        write_cache,
        &[],
        Some(&meta_capture),
        false,
        false,
    )?;
    tx.commit()?;
    let next_gen = written.cache.generation;
    if let Some(slot) = cache {
        *slot = Some(written.cache);
    }
    Ok(next_gen)
}

fn write_cold_history_capture(
    db_path: &Path,
    store: &ColdHistorySharedStore,
    capture: &ColdHistoryPersistCapture,
    full_save: bool,
    cache: Option<&mut Option<PersistMetadataUnitCache>>,
) -> Result<u64> {
    match write_cold_history_capture_to_sqlite(db_path, capture, full_save, cache, false) {
        Ok(next_gen) => {
            store
                .lock_inner()
                .complete_persist_commit(next_gen, capture);
            Ok(next_gen)
        }
        Err(err) => {
            store.lock_inner().abort_persist_commit(capture);
            Err(err)
        }
    }
}

fn commit_cold_history_capture(
    db_path: &Path,
    store: &ColdHistorySharedStore,
    full_save: bool,
    cache: Option<&mut Option<PersistMetadataUnitCache>>,
) -> Result<u64> {
    let capture = store.lock_inner().begin_persist_capture();
    write_cold_history_capture(db_path, store, &capture, full_save, cache)
}

#[test]
fn cold_history_sqlite_explain_query_plans_avoid_scans_and_large_unrelated_payloads() {
    let temp = TestTempRoot::create("cold-history-plans");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);
    let mut conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();

    // Seed initial state including a large 64 KiB unrelated payload in another
    // cold-history row.
    let store = sample_store(temp.path(), "engram-a.db", "proj-a");
    let reg_small = sample_registration("run-small", "proj-a", temp.path(), true, None, None);
    let mut reg_large = sample_registration("run-large", "proj-a", temp.path(), true, None, None);
    reg_large.stage_names.push("X".repeat(64 * 1024));
    {
        let mut inner = state_mutex.lock().unwrap();
        inner
            .test_run_registrations
            .insert("run-small".to_owned(), reg_small);
        inner
            .test_run_registrations
            .insert("run-large".to_owned(), reg_large);
        inner.engram_work_naming_history.push(sample_naming_history(
            &store,
            "work-plan",
            "run-small",
            "claim-1",
            1,
            true,
        ));
    }
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    // Build derived index once.
    {
        let tx = conn.transaction().unwrap();
        let report =
            ensure_cold_history_index_in_tx(&tx, &ColdHistoryRebuildPinHints::default(), 4)
                .unwrap();
        assert!(report.rebuilt);
        tx.commit().unwrap();
    }

    // Zero SQLite triggers must exist (protects PersistFenceMetadataIndex).
    let trigger_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'trigger'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        trigger_count, 0,
        "cold-history index must never create triggers"
    );

    // 1. Forward index lookup & keyset paging (using exact production SQL).
    let forward_plan = explain_query_plan(
        &conn,
        SQL_PAGE_INDEX_KEYS,
        &[
            &"reg_run",
            &"\"run-small\"",
            &"testRunRegistrations",
            &"",
            &10i64,
        ],
    )
    .unwrap();
    assert!(
        forward_plan.iter().any(|line| line.contains("PRIMARY KEY")),
        "forward lookup must use PRIMARY KEY: {forward_plan:?}"
    );
    assert!(
        forward_plan
            .iter()
            .all(|line| !line.contains("SCAN") && !line.contains("TEMP B-TREE")),
        "forward lookup must avoid SCAN and TEMP B-TREE: {forward_plan:?}"
    );

    // 2. Reverse covering lookup for changed-row diffing.
    let reverse_select_plan = explain_query_plan(
        &conn,
        SQL_REVERSE_SELECT_MEMBERSHIPS,
        &[&"testRunRegistrations", &"/run-small"],
    )
    .unwrap();
    assert!(
        reverse_select_plan
            .iter()
            .any(|line| line.contains("idx_state_cold_history_reverse")),
        "reverse select must use idx_state_cold_history_reverse: {reverse_select_plan:?}"
    );
    assert!(
        reverse_select_plan
            .iter()
            .all(|line| !line.contains("SCAN")),
        "reverse select must not table-scan: {reverse_select_plan:?}"
    );

    // 3. Reverse delete for deleted-row cleanup.
    let reverse_delete_plan = explain_query_plan(
        &conn,
        SQL_REVERSE_DELETE_MEMBERSHIPS,
        &[&"testRunRegistrations", &"/run-small"],
    )
    .unwrap();
    assert!(
        reverse_delete_plan
            .iter()
            .any(|line| line.contains("idx_state_cold_history_reverse")),
        "reverse delete must use idx_state_cold_history_reverse: {reverse_delete_plan:?}"
    );
    assert!(
        reverse_delete_plan
            .iter()
            .all(|line| !line.contains("SCAN")),
        "reverse delete must not table-scan: {reverse_delete_plan:?}"
    );

    // 4. PK fetch from state_metadata_units avoids unrelated 64 KiB payload.
    let pk_fetch_plan = explain_query_plan(
        &conn,
        SQL_PK_READ_UNIT,
        &[&"testRunRegistrations", &"/run-small"],
    )
    .unwrap();
    assert!(
        pk_fetch_plan
            .iter()
            .all(|line| line.contains("SEARCH") && !line.contains("SCAN")),
        "PK fetch must seek directly without scanning unrelated payloads: {pk_fetch_plan:?}"
    );

    // 5. Ordered field key page on state_metadata_units.
    let field_page_plan = explain_query_plan(
        &conn,
        SQL_PAGE_FIELD_KEYS,
        &[&"testRunRegistrations", &"", &10i64],
    )
    .unwrap();
    assert!(
        field_page_plan
            .iter()
            .all(|line| !line.contains("SCAN") && !line.contains("TEMP B-TREE")),
        "ordered field key page must use PK without SCAN or TEMP B-TREE: {field_page_plan:?}"
    );

    // 6. Distinct family tuple paging.
    let distinct_plan = explain_query_plan(
        &conn,
        SQL_PAGE_DISTINCT_TUPLES_AFTER,
        &[&"reg_run", &"testRunRegistrations", &"", &10i64],
    )
    .unwrap();
    assert!(
        distinct_plan
            .iter()
            .all(|line| !line.contains("SCAN") && !line.contains("TEMP B-TREE")),
        "distinct tuple paging must use PRIMARY KEY without SCAN or TEMP B-TREE: {distinct_plan:?}"
    );

    // 7. Family entry keyset paging with composite row-value seek on PRIMARY KEY.
    let family_entries_plan = explain_query_plan(
        &conn,
        SQL_PAGE_FAMILY_ENTRIES_AFTER,
        &[
            &"reg_run",
            &"testRunRegistrations",
            &"\"run-large\"",
            &"/run-large",
            &10i64,
        ],
    )
    .unwrap();
    assert!(
        family_entries_plan.iter().any(|line| {
            line.contains("PRIMARY KEY") && line.contains("(tuple_key,field_name,item_key)>(?,?,?)")
        }),
        "family entry paging must seek with composite row-value bound on PRIMARY KEY: {family_entries_plan:?}"
    );
    assert!(
        family_entries_plan
            .iter()
            .all(|line| !line.contains("SCAN") && !line.contains("TEMP B-TREE")),
        "family entry paging must avoid SCAN and TEMP B-TREE: {family_entries_plan:?}"
    );

    // Verify fetching `run-small` via shared store touches only 1 PK unit and
    // never fetches the 64 KiB `run-large` payload.
    let (shared, report) = ColdHistorySharedStore::open_or_rebuild(
        db_path,
        ColdHistoryBudget::new(2, 4096, 16),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!report.rebuilt);
    reset_test_cold_history_sqlite_stats();
    let rows = shared
        .query(&ColdHistoryQuery::RegRun("run-small"))
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].item_key, "/run-small");
    let stats = test_cold_history_sqlite_stats();
    assert_eq!(stats.index_key_probes, 2);
    assert_eq!(
        stats.pk_unit_fetches, 1,
        "must PK-fetch only the matched small row, never 64 KiB sibling"
    );
}

#[test]
fn cold_history_shared_extractors_preserve_optional_absent_stores_aliases_duplicates_and_opaque_sightings()
 {
    let temp = TestTempRoot::create("cold-history-extractors");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);
    let mut conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();

    let store_a = sample_store(temp.path(), "store-a.db", "proj-shared");
    let store_b = sample_store(temp.path(), "store-b.db", "proj-shared");

    let obs_none = sample_observation(
        temp.path(),
        "exec-none",
        "run-opt-1",
        Some("art-1"),
        None,
        None,
        None,
        None,
        "tool-t",
        true,
        vec![
            sample_evidence_association(&store_a, "w-same", "run-opt-1", "c-a", "prod-1"),
            sample_evidence_association(&store_b, "w-same", "run-opt-1", "c-b", "prod-2"),
        ],
    );
    let obs_empty = sample_observation(
        temp.path(),
        "exec-empty",
        "run-opt-2",
        Some("art-2"),
        Some(""),
        Some(""),
        Some(""),
        Some(""),
        "tool-t",
        true,
        vec![],
    );
    let obs_named = sample_observation(
        temp.path(),
        "exec-named",
        "run-opt-3",
        Some("art-3"),
        Some("proj-x"),
        Some("sess-x"),
        Some("grant-x"),
        Some("rt-x"),
        "tool-t",
        false,
        vec![],
    );

    let reg_causal = sample_registration(
        "run-causal-1",
        "proj-x",
        temp.path(),
        true,
        Some("/repo/plain-root"),
        Some("mailbox-message-11111111-1111-4111-8111-111111111111"),
    );
    let cmp_row = sample_compacted(
        "run-causal-1",
        Some(reg_causal.clone()),
        vec![obs_none.clone()],
        &obs_none,
    );

    let hist_a0 = sample_naming_history(&store_a, "w-same", "run-a0", "claim-a0", 1, true);
    let hist_a1 = sample_naming_history(&store_a, "w-same", "run-a1", "claim-a1", 2, true);
    let hist_b2 = sample_naming_history(&store_b, "w-same", "run-b2", "claim-b2", 1, true);

    let opaque_dup = json!({
        "unknown_version": 99,
        "nested": [null, false, { "opaque_key": "exact-value" }]
    });
    let opaque_other = json!({
        "unknown_version": 99,
        "nested": [null, true, { "opaque_key": "different-value" }]
    });

    let mut mem_regs = TestRunRegistrationStore::default();
    mem_regs.insert("run-causal-1".to_owned(), reg_causal.clone());
    let mut mem_obs = TestRunObservationStore::default();
    mem_obs.insert("exec-none".to_owned(), obs_none.clone());
    mem_obs.insert("exec-empty".to_owned(), obs_empty.clone());
    mem_obs.insert("exec-named".to_owned(), obs_named.clone());
    let mut mem_cmp = TestRunCompactedStore::default();
    mem_cmp.insert("run-causal-1".to_owned(), cmp_row.clone());

    {
        let mut inner = state_mutex.lock().unwrap();
        inner.test_run_registrations = mem_regs.clone();
        inner.test_run_observations = mem_obs.clone();
        inner.test_run_compacted = mem_cmp.clone();
        inner.engram_work_naming_history.push(hist_a0.clone());
        inner.engram_work_naming_history.push(hist_a1.clone());
        inner.engram_work_naming_history.push(hist_b2.clone());
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(opaque_dup.clone()));
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(opaque_other.clone()));
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(opaque_dup.clone()));
    }

    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    let (shared, report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(1, 2048, 8),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(report.rebuilt);
    assert_eq!(
        report.logical_totals[&ColdHistoryField::EngramWorkNamingHistory],
        3
    );
    assert_eq!(
        report.logical_totals[&ColdHistoryField::EngramSourceSightings],
        3
    );

    // Optional vs empty-string vs non-empty distinctions on observations:
    let none_proj = shared
        .query(&ColdHistoryQuery::ObsTerminalByProject(None))
        .unwrap();
    assert_eq!(
        none_proj
            .iter()
            .map(|r| r.item_key.as_str())
            .collect::<Vec<_>>(),
        vec!["/exec-none"]
    );
    let empty_proj = shared
        .query(&ColdHistoryQuery::ObsTerminalByProject(Some("")))
        .unwrap();
    assert_eq!(
        empty_proj
            .iter()
            .map(|r| r.item_key.as_str())
            .collect::<Vec<_>>(),
        vec!["/exec-empty"]
    );
    let named_proj = shared
        .query(&ColdHistoryQuery::ObsTerminalByProject(Some("proj-x")))
        .unwrap();
    assert!(
        named_proj.is_empty(),
        "unfinished observation must not appear in terminal_by_project"
    );

    let check_none: TestRunCheckBucket = (None, None, "tool-t".to_owned());
    let check_empty: TestRunCheckBucket = (
        Some(String::new()),
        Some(String::new()),
        "tool-t".to_owned(),
    );
    let check_named: TestRunCheckBucket = (
        Some("sess-x".to_owned()),
        Some("grant-x".to_owned()),
        "tool-t".to_owned(),
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsCheck(&check_none))
            .unwrap()[0]
            .item_key,
        format!("/{}", mem_obs.index().check(&check_none).next().unwrap())
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsCheck(&check_empty))
            .unwrap()[0]
            .item_key,
        format!("/{}", mem_obs.index().check(&check_empty).next().unwrap())
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsCheck(&check_named))
            .unwrap()[0]
            .item_key,
        format!("/{}", mem_obs.index().check(&check_named).next().unwrap())
    );

    let rt_empty: TestRunRuntimeToolBucket = (
        Some(String::new()),
        Some(String::new()),
        "tool-t".to_owned(),
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsRuntimeTool(&rt_empty))
            .unwrap()[0]
            .item_key,
        format!(
            "/{}",
            mem_obs.index().runtime_tool(&rt_empty).next().unwrap()
        )
    );

    let lc_a = TestRunLifecycleKey::new(
        &store_a,
        "root-exec-run-opt-1",
        "w-same",
        "run-opt-1",
        "c-a",
    );
    let lc_b = TestRunLifecycleKey::new(
        &store_b,
        "root-exec-run-opt-1",
        "w-same",
        "run-opt-1",
        "c-b",
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsLifecycle(&lc_a))
            .unwrap()[0]
            .item_key,
        "/exec-none"
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsLifecycle(&lc_b))
            .unwrap()[0]
            .item_key,
        "/exec-none"
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsProducer("prod-1"))
            .unwrap()[0]
            .item_key,
        "/exec-none"
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsProducer("prod-2"))
            .unwrap()[0]
            .item_key,
        "/exec-none"
    );

    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsTerminalArtifactRun("art-1"))
            .unwrap()[0]
            .item_key,
        "/exec-none"
    );
    assert!(
        shared
            .query(&ColdHistoryQuery::ObsUnfinishedArtifactRun("art-1"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::ObsUnfinishedArtifactRun("art-3"))
            .unwrap()[0]
            .item_key,
        "/exec-named"
    );
    assert_eq!(
        shared
            .query_distinct_tuples(ColdHistoryIndexFamily::ObsUnfinishedArtifactRun)
            .unwrap(),
        BTreeSet::from(["\"art-3\"".to_owned()])
    );

    let causal_key = crate::test_run::test_run_causal_key(&reg_causal).unwrap();
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::RegCausal(&causal_key))
            .unwrap()[0]
            .item_key,
        format!("/{}", mem_regs.index().causal(&causal_key).next().unwrap())
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::RegCausalExecution(
                "exec-causal-run-causal-1"
            ))
            .unwrap()[0]
            .item_key,
        "/run-causal-1"
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::RegPlainWriter("/repo/plain-root"))
            .unwrap()[0]
            .item_key,
        "/run-causal-1"
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::CmpCausal(&causal_key))
            .unwrap()[0]
            .item_key,
        format!("/{}", mem_cmp.index().causal(&causal_key).next().unwrap())
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::CmpLifecycle(&lc_b))
            .unwrap()[0]
            .item_key,
        format!("/{}", mem_cmp.index().lifecycle(&lc_b).next().unwrap())
    );
    assert_eq!(
        shared
            .query(&ColdHistoryQuery::CmpExecution("exec-none"))
            .unwrap()[0]
            .item_key,
        format!(
            "/{}",
            mem_cmp.index().execution("exec-none").next().unwrap()
        )
    );

    let work_a = shared
        .query(&ColdHistoryQuery::NamingWork(&store_a, "w-same"))
        .unwrap();
    assert_eq!(
        work_a
            .iter()
            .map(|r| r.item_key.as_str())
            .collect::<Vec<_>>(),
        vec!["/00000000000000000000", "/00000000000000000001"]
    );
    let work_b = shared
        .query(&ColdHistoryQuery::NamingWork(&store_b, "w-same"))
        .unwrap();
    assert_eq!(
        work_b
            .iter()
            .map(|r| r.item_key.as_str())
            .collect::<Vec<_>>(),
        vec!["/00000000000000000002"]
    );
    let decoded_b: EngramWorkNamingHistory = serde_json::from_str(&work_b[0].value_json).unwrap();
    assert_eq!(
        decoded_b, hist_b2,
        "frontier, epoch, proofs and fields must survive verbatim"
    );
    let bound_run = shared
        .query(&ColdHistoryQuery::NamingBoundRun(&store_a, "run-a1"))
        .unwrap();
    assert_eq!(
        bound_run
            .iter()
            .map(|r| r.item_key.as_str())
            .collect::<Vec<_>>(),
        vec!["/00000000000000000001"]
    );

    let exact_hits = shared
        .query(&ColdHistoryQuery::SightingExact(&opaque_dup))
        .unwrap();
    assert_eq!(
        exact_hits
            .iter()
            .map(|r| r.item_key.as_str())
            .collect::<Vec<_>>(),
        vec!["/00000000000000000000", "/00000000000000000002"]
    );
    let mut read_conn = open_sqlite_state_read_connection(&db_path).unwrap();
    let stream_tx = read_conn.transaction().unwrap();
    assert_eq!(
        find_sighting_exact_streaming(&stream_tx, &opaque_dup, 1).unwrap(),
        vec!["/00000000000000000000", "/00000000000000000002"]
    );
    drop(stream_tx);

    // Stable canonical sighting tag: key-order independent and type-distinct,
    // independent of std::hash::Hash / serde_json internal layouts.
    let obj_ab = json!({"a": 2, "b": 1});
    let obj_ba = json!({"b": 1, "a": 2});
    assert_eq!(
        canonical_sighting_value_tag(&obj_ab),
        canonical_sighting_value_tag(&obj_ba)
    );
    let distinct_type_tags = BTreeSet::from([
        canonical_sighting_value_tag(&json!(null)),
        canonical_sighting_value_tag(&json!(true)),
        canonical_sighting_value_tag(&json!(1)),
        canonical_sighting_value_tag(&json!("1")),
    ]);
    assert_eq!(distinct_type_tags.len(), 4);

    // Forced tag collision: verify exact JSON equality rejects colliding non-equal
    // values while returning exact duplicates in ordinal order.
    with_test_metadata_unit_tag_override(0xdead_beef_cafe_babe, || {
        let tx = conn.transaction().unwrap();
        let rebuilt = crate::persist::cold_history::sqlite_index::rebuild_cold_history_index_in_tx(
            &tx,
            &ColdHistoryRebuildPinHints::default(),
            2,
        )
        .unwrap();
        assert!(rebuilt.rebuilt);
        tx.commit().unwrap();
        let read_tx = conn.transaction().unwrap();
        let hits = find_sighting_exact_indexed(&read_tx, &opaque_dup, 2).unwrap();
        drop(read_tx);
        assert_eq!(
            hits,
            vec!["/00000000000000000000", "/00000000000000000002"],
            "colliding tag bucket must verify exact JSON value equality"
        );
    });
}

#[test]
fn cold_history_atomic_writer_maintenance_legacy_rebuild_and_reopen_parity() {
    let temp = TestTempRoot::create("cold-history-writer-rebuild");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);
    let store = sample_store(temp.path(), "legacy.db", "proj-leg");
    let reg_active = sample_registration("run-active", "proj-leg", temp.path(), false, None, None);
    let reg_settled = sample_registration("run-settled", "proj-leg", temp.path(), true, None, None);
    let obs_settled = sample_observation(
        temp.path(),
        "exec-settled",
        "run-settled",
        Some("run-settled"),
        Some("proj-leg"),
        Some("sess-1"),
        None,
        None,
        "tool-1",
        true,
        vec![],
    );
    {
        let mut inner = state_mutex.lock().unwrap();
        inner
            .test_run_registrations
            .insert("run-active".to_owned(), reg_active);
        inner
            .test_run_registrations
            .insert("run-settled".to_owned(), reg_settled);
        inner
            .test_run_observations
            .insert("exec-settled".to_owned(), obs_settled);
        inner.engram_work_naming_history.push(sample_naming_history(
            &store,
            "w-settled",
            "run-settled",
            "claim-settled",
            1,
            true,
        ));
    }

    // Legacy write (no cold-history index initialized yet).
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    {
        let conn = open_sqlite_state_read_connection(&db_path).unwrap();
        assert_eq!(
            cold_history_index_status(&conn).unwrap(),
            ColdHistoryIndexStatus::Absent
        );
        let generation = metadata_unit_generation(&conn).unwrap();
        let unbuilt_store = ColdHistorySharedStore::new(
            db_path.clone(),
            ColdHistoryBudget::new(2, 4096, 16),
            generation,
        );
        let err = unbuilt_store
            .query(&ColdHistoryQuery::RegRun("run-settled"))
            .unwrap_err();
        assert!(
            matches!(
                err,
                ColdHistoryError::IndexUnavailable(ColdHistoryIndexStatus::Absent)
            ),
            "missing index must refuse negative reliance: {err}"
        );
    }

    // Legacy single-pass consistent rebuild restores active subset only.
    reset_test_cold_history_sqlite_stats();
    let (_shared, rebuild_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(2, 4096, 16),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(rebuild_report.rebuilt);
    assert_eq!(
        rebuild_report
            .active_subset
            .get(&ColdHistoryField::TestRunRegistrations)
            .map(|m| m.keys().cloned().collect::<Vec<_>>()),
        Some(vec!["/run-active".to_owned()]),
        "only active registration should be restored hot; settled rows stay cold"
    );
    assert!(
        !rebuild_report
            .active_subset
            .contains_key(&ColdHistoryField::TestRunObservations),
        "settled observations must not be loaded into active subset"
    );
    assert!(
        !rebuild_report
            .active_subset
            .contains_key(&ColdHistoryField::EngramWorkNamingHistory),
        "settled naming history must not be loaded into active subset"
    );

    // Reopen must NOT rescan or rebuild AND must restore the exact same active
    // subset (inherently active rows + dependencies) as the full rebuild!
    reset_test_cold_history_sqlite_stats();
    let (reopened, reopen_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(2, 4096, 16),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!reopen_report.rebuilt);
    assert_eq!(reopen_report.rows_streamed, 0);
    assert_eq!(test_cold_history_sqlite_stats().rebuild_count, 0);
    assert_eq!(
        reopen_report.active_subset, rebuild_report.active_subset,
        "current-index reopen must restore the exact same active subset as rebuild"
    );
    assert!(
        reopened
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunRegistrations, "/run-active"),
        "inherently active row must be hot after current-index reopen"
    );
    assert!(
        !reopened
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunRegistrations, "/run-settled"),
        "settled row must stay cold on current-index reopen"
    );

    // Atomic incremental maintenance via ordinary `persist_delta_via_cache`:
    // 1. Unindexed field mutation on `exec-settled` -> 1 reverse probe, 0 index writes!
    reset_test_cold_history_sqlite_stats();
    state_mutex
        .lock()
        .unwrap()
        .test_run_observations
        .update_unindexed_fields("exec-settled", |obs| {
            obs.observed_at = "2026-12-17T00:09:99Z".to_owned();
        });
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);
    let stats_unindexed = test_cold_history_sqlite_stats();
    assert_eq!(stats_unindexed.delta_reverse_probes, 1);
    assert_eq!(stats_unindexed.delta_unchanged_skips, 1);
    assert_eq!(stats_unindexed.delta_memberships_deleted, 0);
    assert_eq!(stats_unindexed.delta_memberships_inserted, 0);

    // 2. Indexed field change (project_id changes on `exec-settled`): removes 1
    //    old membership and inserts 1 new membership atomically.
    reset_test_cold_history_sqlite_stats();
    state_mutex
        .lock()
        .unwrap()
        .test_run_observations
        .update("exec-settled", |obs| {
            obs.summary.project_id = Some("proj-moved".to_owned());
        });
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);
    let stats_moved = test_cold_history_sqlite_stats();
    assert_eq!(stats_moved.delta_reverse_probes, 1);
    assert_eq!(stats_moved.delta_memberships_deleted, 1);
    assert_eq!(stats_moved.delta_memberships_inserted, 1);

    let (verified_store, verified_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(2, 4096, 16),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!verified_report.rebuilt);
    assert!(
        verified_store
            .query(&ColdHistoryQuery::ObsTerminalByProject(Some("proj-leg")))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        verified_store
            .query(&ColdHistoryQuery::ObsTerminalByProject(Some("proj-moved")))
            .unwrap()[0]
            .item_key,
        "/exec-settled"
    );

    // 3. Incompatible version & missing reverse index trigger single rebuild.
    {
        let conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        conn.execute(
            "UPDATE meta SET value = '999' WHERE key = ?1",
            rusqlite::params![COLD_HISTORY_INDEX_VERSION_KEY],
        )
        .unwrap();
        assert_eq!(
            cold_history_index_status(&conn).unwrap(),
            ColdHistoryIndexStatus::NeedsRebuild {
                reason: ColdHistoryRebuildReason::IncompatibleVersion
            }
        );
        conn.execute("DROP INDEX idx_state_cold_history_reverse", [])
            .unwrap();
        assert_eq!(
            cold_history_index_status(&conn).unwrap(),
            ColdHistoryIndexStatus::NeedsRebuild {
                reason: ColdHistoryRebuildReason::IncompatibleSchema
            }
        );
    }
    let (_repaired, repair_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(2, 4096, 16),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(repair_report.rebuilt);
    let conn = open_sqlite_state_read_connection(&db_path).unwrap();
    assert!(matches!(
        cold_history_index_status(&conn).unwrap(),
        ColdHistoryIndexStatus::Current { .. }
    ));

    // 4. Verify classified unindexable JSON invalidates index cleanly while a
    //    SQLite DML error propagates out of the transaction without swallowing.
    {
        let mut wconn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        let tx = wconn.transaction().unwrap();
        let outcome =
            crate::persist::cold_history::sqlite_index::upsert_cold_history_index_entry_in_tx(
                &tx,
                ColdHistoryField::TestRunRegistrations,
                "/bad-json",
                "entry",
                "{not-valid-registration-json",
            )
            .unwrap();
        assert!(
            matches!(
                outcome,
                crate::persist::cold_history::sqlite_index::ColdHistoryIndexUpsertOutcome::Unindexable(_)
            ),
            "unparseable unit must be classified as Unindexable, not a SQLite error"
        );
        // Dropping the index table mid-tx and attempting an index write MUST
        // return Err (SQLite error propagated, never classified as Unindexable).
        tx.execute("DROP TABLE state_cold_history_index", [])
            .unwrap();
        let sql_err =
            crate::persist::cold_history::sqlite_index::upsert_cold_history_index_entry_in_tx(
                &tx,
                ColdHistoryField::EngramSourceSightings,
                "/00000000000000000000",
                "entry",
                "{\"ok\":true}",
            )
            .unwrap_err();
        assert!(
            sql_err.to_string().contains("no such table")
                || format!("{sql_err:#}").contains("state_cold_history_index"),
            "SQLite errors must propagate directly: {sql_err:#}"
        );
        // Dropping tx rolls back cleanly so durable DB stays intact.
        drop(tx);
    }
    let conn_after_rb = open_sqlite_state_read_connection(&db_path).unwrap();
    assert!(matches!(
        cold_history_index_status(&conn_after_rb).unwrap(),
        ColdHistoryIndexStatus::Current { .. }
    ));
}

#[test]
fn cold_history_tiny_budget_lru_eviction_pinning_oversized_and_full_save_preservation() {
    let temp = TestTempRoot::create("cold-history-budget-fullsave");
    let db_path = temp.path().join("termal.sqlite");
    let store_a = sample_store(temp.path(), "budget.db", "proj-b");

    let state_mutex = init_sqlite_state_and_mutex(&db_path);
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    let reg1 = sample_registration("run-1", "proj-b", temp.path(), true, None, None);
    let reg2 = sample_registration("run-2", "proj-b", temp.path(), true, None, None);

    let obs1 = sample_observation(
        temp.path(),
        "exec-1",
        "run-1",
        Some("run-1"),
        Some("proj-b"),
        Some("s1"),
        None,
        None,
        "tool-b",
        true,
        vec![],
    );
    let cmp1 = sample_compacted("run-cmp-1", None, vec![], &obs1);
    let hist0 = sample_naming_history(&store_a, "w-0", "run-h0", "c-0", 1, true);
    let hist1 = sample_naming_history(&store_a, "w-1", "run-h1", "c-1", 1, true);
    let hist2 = sample_naming_history(&store_a, "w-2", "run-h2", "c-2", 1, true);
    let sight0 = EngramSourceSightingOwner(json!({"idx": 0, "tag": "alpha"}));
    let sight1 = EngramSourceSightingOwner(json!({"idx": 1, "tag": "beta"}));

    // Derive byte caps from the serialized fixture rows so host temp path
    // lengths and Windows backslash JSON escaping cannot push `hist0` over
    // `max_single_row_bytes` while `reg_oversized` remains strictly oversized.
    let reg1_row = ColdHistoryRow::from_unit_json(
        ColdHistoryField::TestRunRegistrations,
        "/run-1".to_owned(),
        serde_json::to_string(&reg1).unwrap(),
    )
    .unwrap();
    let reg2_row = ColdHistoryRow::from_unit_json(
        ColdHistoryField::TestRunRegistrations,
        "/run-2".to_owned(),
        serde_json::to_string(&reg2).unwrap(),
    )
    .unwrap();
    let hist0_row = ColdHistoryRow::from_unit_json(
        ColdHistoryField::EngramWorkNamingHistory,
        ColdHistoryField::physical_key_for_ordinal(0),
        serde_json::to_string(&hist0).unwrap(),
    )
    .unwrap();
    let sight0_row = ColdHistoryRow::from_unit_json(
        ColdHistoryField::EngramSourceSightings,
        ColdHistoryField::physical_key_for_ordinal(0),
        serde_json::to_string(&sight0).unwrap(),
    )
    .unwrap();
    let sight1_row = ColdHistoryRow::from_unit_json(
        ColdHistoryField::EngramSourceSightings,
        ColdHistoryField::physical_key_for_ordinal(1),
        serde_json::to_string(&sight1).unwrap(),
    )
    .unwrap();
    let single_row_limit = [
        reg1_row.payload_bytes(),
        reg2_row.payload_bytes(),
        hist0_row.payload_bytes(),
        sight0_row.payload_bytes(),
        sight1_row.payload_bytes(),
    ]
    .into_iter()
    .max()
    .unwrap()
        + 256;
    let max_settled_bytes = (hist0_row.total_resident_bytes()
        + sight0_row
            .total_resident_bytes()
            .max(sight1_row.total_resident_bytes()))
    .max(reg1_row.total_resident_bytes())
    .max(reg2_row.total_resident_bytes())
        + 512;
    let oversized_stage_len = single_row_limit + 512;
    let mut reg_oversized = sample_registration("run-big", "proj-b", temp.path(), true, None, None);
    reg_oversized
        .stage_names
        .push("B".repeat(oversized_stage_len));
    let reg_oversized_row = ColdHistoryRow::from_unit_json(
        ColdHistoryField::TestRunRegistrations,
        "/run-big".to_owned(),
        serde_json::to_string(&reg_oversized).unwrap(),
    )
    .unwrap();

    let budget =
        ColdHistoryBudget::new(2, max_settled_bytes, 16).with_single_row_limit(single_row_limit);
    assert!(
        !budget.is_oversized(&reg1_row)
            && !budget.is_oversized(&reg2_row)
            && !budget.is_oversized(&hist0_row)
            && !budget.is_oversized(&sight0_row)
            && !budget.is_oversized(&sight1_row),
        "normal fixture rows must fit within the derived settled budget regardless of temp path length"
    );
    assert!(
        budget.is_oversized(&reg_oversized_row),
        "oversized registration must exceed the derived single-row limit"
    );
    let (shared, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    {
        let mut guard = shared.lock_inner();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-1".to_owned(),
                serde_json::to_string(&reg1).unwrap(),
                false,
                [
                    ColdHistoryPinKind::Wait,
                    ColdHistoryPinKind::PendingVerification,
                ],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-2".to_owned(),
                serde_json::to_string(&reg2).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-big".to_owned(),
                serde_json::to_string(&reg_oversized).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunObservations,
                "/exec-1".to_owned(),
                serde_json::to_string(&obs1).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunCompacted,
                "/run-cmp-1".to_owned(),
                serde_json::to_string(&cmp1).unwrap(),
                false,
                [],
            )
            .unwrap();
        for (ord, hist) in [&hist0, &hist1, &hist2].into_iter().enumerate() {
            guard
                .stage_upsert(
                    ColdHistoryField::EngramWorkNamingHistory,
                    ColdHistoryField::physical_key_for_ordinal(ord),
                    serde_json::to_string(hist).unwrap(),
                    false,
                    [],
                )
                .unwrap();
        }
        for (ord, sight) in [&sight0, &sight1].into_iter().enumerate() {
            guard
                .stage_upsert(
                    ColdHistoryField::EngramSourceSightings,
                    ColdHistoryField::physical_key_for_ordinal(ord),
                    serde_json::to_string(sight).unwrap(),
                    false,
                    [],
                )
                .unwrap();
        }
        let before_counts = guard.residency_counts();
        assert_eq!(before_counts.dirty_entries, 10);
        assert_eq!(before_counts.settled_entries, 0);
        assert_eq!(before_counts.active_entries, 0);
    }

    let gen_after_commit = commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    assert!(gen_after_commit >= 2);

    {
        let guard = shared.lock_inner();
        let counts = guard.residency_counts();
        assert_eq!(counts.dirty_entries, 0);
        assert_eq!(
            counts.active_entries, 1,
            "run-1 must stay pinned in active_rows"
        );
        assert!(
            counts.settled_entries <= budget.max_settled_entries,
            "global settled entries across all 5 fields must obey tiny budget: {counts:?}"
        );
        assert!(
            counts.settled_bytes <= budget.max_settled_bytes,
            "global settled bytes (rows+memberships) must obey budget: {counts:?}"
        );
        assert!(
            counts.settled_memberships <= budget.max_settled_memberships,
            "global settled memberships must obey budget: {counts:?}"
        );
        assert!(
            counts.oversized_bypasses >= 1,
            "oversized registration must bypass settled LRU retention: {counts:?}"
        );
        assert!(
            !guard.is_resident(ColdHistoryField::TestRunRegistrations, "/run-big"),
            "oversized row must not remain resident after commit"
        );
        assert!(
            guard.is_resident(ColdHistoryField::TestRunRegistrations, "/run-1"),
            "pinned row must remain resident"
        );
        assert_eq!(counts.transient_page_entries, 0);
        assert_eq!(counts.transient_page_bytes, 0);
    }

    // Terminal alone is insufficient: removing Wait pin while PendingVerification
    // remains must keep `/run-1` pinned in active_rows; live reader pin also holds it.
    {
        let mut guard = shared.lock_inner();
        guard.unpin_key(
            ColdHistoryField::TestRunRegistrations,
            "/run-1",
            ColdHistoryPinKind::Wait,
        );
        assert_eq!(guard.residency_counts().active_entries, 1);
        guard.acquire_live_reader_pin(ColdHistoryField::TestRunRegistrations, "/run-1");
        guard.unpin_key(
            ColdHistoryField::TestRunRegistrations,
            "/run-1",
            ColdHistoryPinKind::PendingVerification,
        );
        assert_eq!(
            guard.residency_counts().active_entries,
            1,
            "live reader pin must hold row in active_rows"
        );
        guard.release_live_reader_pin(ColdHistoryField::TestRunRegistrations, "/run-1");
        assert_eq!(
            guard.residency_counts().active_entries,
            0,
            "releasing final pin transitions clean row out of active_rows"
        );
        let total_before = guard.logical_total(ColdHistoryField::TestRunRegistrations);
        let evicted =
            guard.evict_clean_settled_key(ColdHistoryField::TestRunRegistrations, "/run-1");
        assert!(evicted);
        assert_eq!(
            guard.logical_total(ColdHistoryField::TestRunRegistrations),
            total_before
        );
        assert_eq!(guard.residency_counts().dirty_tombstones, 0);
    }

    let big_read = shared
        .get_by_physical_key(ColdHistoryField::TestRunRegistrations, "/run-big")
        .unwrap()
        .expect("oversized row must remain durably readable");
    let big_decoded: TestRunRegistration = serde_json::from_str(&big_read.value_json).unwrap();
    assert_eq!(big_decoded.stage_names[0].len(), oversized_stage_len);
    assert!(
        !shared
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunRegistrations, "/run-big"),
        "reading oversized row must still bypass settled retention"
    );

    // Atomic vector ordinal shift removing ordinal 1 while ordinal 0 is cold.
    shared
        .remove_vec_ordinal_atomic(ColdHistoryField::EngramWorkNamingHistory, 1)
        .unwrap();
    assert_eq!(
        shared
            .lock_inner()
            .logical_total(ColdHistoryField::EngramWorkNamingHistory),
        2
    );

    // Compaction replacement + failed commit rollback + superseding mutation.
    let cmp_after = sample_compacted("run-1", Some(reg1.clone()), vec![obs1.clone()], &obs1);
    shared
        .lock_inner()
        .stage_compaction_replacement(
            "/run-1".to_owned(),
            serde_json::to_string(&cmp_after).unwrap(),
            false,
            &[("/run-1".to_owned(), true)],
            &[("/exec-1".to_owned(), true)],
        )
        .unwrap();

    // Failed commit rollback keeps all dirty entries pinned.
    {
        let capture = shared.lock_inner().begin_persist_capture();
        shared.lock_inner().abort_persist_commit(&capture);
        let counts = shared.lock_inner().residency_counts();
        assert!(counts.dirty_entries >= 4);
        assert!(counts.dirty_tombstones >= 3);
    }

    // Superseding mutation while commit is in flight stays pinned after older commit lands.
    let inflight_capture = shared.lock_inner().begin_persist_capture();
    let mut reg2_superseding = reg2.clone();
    reg2_superseding
        .stage_names
        .push("superseding-v2".to_owned());
    shared
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-2".to_owned(),
            serde_json::to_string(&reg2_superseding).unwrap(),
            true,
            [],
        )
        .unwrap();
    write_cold_history_capture(&db_path, &shared, &inflight_capture, true, None).unwrap();

    assert_eq!(shared.lock_inner().residency_counts().dirty_entries, 1);
    let read_sup = shared
        .get_by_physical_key(ColdHistoryField::TestRunRegistrations, "/run-2")
        .unwrap()
        .unwrap();
    let decoded_sup: TestRunRegistration = serde_json::from_str(&read_sup.value_json).unwrap();
    assert_eq!(decoded_sup.stage_names, vec!["superseding-v2".to_owned()]);

    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    assert_eq!(shared.lock_inner().residency_counts().dirty_entries, 0);

    // Full save preserved all omitted cold units and exact logical totals!
    let read_conn = open_sqlite_state_read_connection(&db_path).unwrap();
    assert_eq!(
        read_field_header_total(&read_conn, ColdHistoryField::TestRunRegistrations).unwrap(),
        2
    );
    assert!(
        read_unit_by_pk(
            &read_conn,
            ColdHistoryField::TestRunRegistrations,
            "/run-big"
        )
        .unwrap()
        .is_some(),
        "full save must preserve omitted cold oversized unit"
    );
    assert!(
        read_unit_by_pk(&read_conn, ColdHistoryField::TestRunRegistrations, "/run-1")
            .unwrap()
            .is_none(),
        "explicit tombstone must delete durable record"
    );
    assert_eq!(
        read_field_header_total(&read_conn, ColdHistoryField::TestRunObservations).unwrap(),
        0
    );
    assert_eq!(
        read_field_header_total(&read_conn, ColdHistoryField::TestRunCompacted).unwrap(),
        2
    );
    assert_eq!(
        read_field_header_total(&read_conn, ColdHistoryField::EngramWorkNamingHistory).unwrap(),
        2
    );
    assert_eq!(
        read_field_header_total(&read_conn, ColdHistoryField::EngramSourceSightings).unwrap(),
        2
    );

    let mut streamed_history = Vec::new();
    shared
        .stream_complete_field(ColdHistoryField::EngramWorkNamingHistory, |k, v| {
            let h: EngramWorkNamingHistory = serde_json::from_str(v)?;
            streamed_history.push((k.to_owned(), h.work_id));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(
        streamed_history,
        vec![
            ("/00000000000000000000".to_owned(), "w-0".to_owned()),
            ("/00000000000000000001".to_owned(), "w-2".to_owned()),
        ]
    );

    let (reopened, reopen_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path,
        budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!reopen_report.rebuilt);
    assert_eq!(
        reopened
            .query(&ColdHistoryQuery::NamingWork(&store_a, "w-2"))
            .unwrap()[0]
            .item_key,
        "/00000000000000000001"
    );
    assert!(
        reopened
            .query(&ColdHistoryQuery::NamingWork(&store_a, "w-1"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        reopened
            .query(&ColdHistoryQuery::CmpSummaryRun("run-1"))
            .unwrap()[0]
            .item_key,
        "/run-1"
    );
    assert_eq!(
        reopened
            .query(&ColdHistoryQuery::SightingExact(&sight1.0))
            .unwrap()[0]
            .item_key,
        "/00000000000000000001"
    );

    // Explicitly verify LRU recency order under max_settled_entries == 2 for
    // BOTH point reads AND indexed lookups:
    // load sighting 0, then sighting 1, query sighting 0 through the index so
    // sighting 1 becomes LRU, then load naming history 0 -> sighting 1 is
    // evicted while sighting 0 and naming history 0 remain resident.
    let _ = reopened
        .get_by_physical_key(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000",
        )
        .unwrap()
        .unwrap();
    let _ = reopened
        .get_by_physical_key(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000001",
        )
        .unwrap()
        .unwrap();
    // Query sighting 0 via its derived index to make it MRU.
    let idx_hits = reopened
        .query(&ColdHistoryQuery::SightingExact(&sight0.0))
        .unwrap();
    assert_eq!(idx_hits.len(), 1);
    assert_eq!(idx_hits[0].item_key, "/00000000000000000000");
    // Loading a third settled row across fields must evict LRU (sighting 1).
    let _ = reopened
        .get_by_physical_key(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000",
        )
        .unwrap()
        .unwrap();
    {
        let guard = reopened.lock_inner();
        assert!(guard.is_resident(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000"
        ));
        assert!(!guard.is_resident(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000001"
        ));
        assert!(guard.is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000"
        ));
        assert_eq!(guard.residency_counts().settled_entries, 2);
    }

    // Verify a pin acquired while a key is cold retains the fetched row in
    // `active_rows` so subsequent reads hit memory with 0 SQLite probes.
    reopened.lock_inner().acquire_live_reader_pin(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000001",
    );
    reopened.lock_inner().reset_operation_counts();
    let cold_pinned_first = reopened
        .get_by_physical_key(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000001",
        )
        .unwrap()
        .unwrap();
    assert_eq!(cold_pinned_first.item_key, "/00000000000000000001");
    assert_eq!(reopened.lock_inner().operation_counts().sqlite_probes, 1);
    assert_eq!(reopened.lock_inner().residency_counts().active_entries, 1);
    let cold_pinned_second = reopened
        .get_by_physical_key(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000001",
        )
        .unwrap()
        .unwrap();
    assert_eq!(cold_pinned_second.item_key, "/00000000000000000001");
    assert_eq!(
        reopened.lock_inner().operation_counts().sqlite_probes,
        1,
        "second read while cold-acquired pin is held must hit active_rows with 0 extra SQLite probes"
    );
    reopened.lock_inner().release_live_reader_pin(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000001",
    );
    assert_eq!(reopened.lock_inner().residency_counts().active_entries, 0);

    // Non-tail vector deletion via `stage_logical_delete` or
    // `rehydrate_before_mutation` returning `None` MUST be rejected cleanly so
    // `truncate_tail` can never delete the wrong ordinal.
    let mid_del_err = reopened
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000",
            true,
        )
        .unwrap_err();
    assert!(matches!(mid_del_err, ColdHistoryError::InvalidOperation(_)));
    let mid_rehydrate_err = reopened
        .rehydrate_before_mutation(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000",
            |_| Ok(None),
            [],
        )
        .unwrap_err();
    assert!(matches!(
        mid_rehydrate_err,
        ColdHistoryError::InvalidOperation(_)
    ));
    assert_eq!(
        reopened
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        2
    );

    // Verify ordered keyset paging across the complete field.
    let page1 = reopened
        .page_complete_field_keys(ColdHistoryField::EngramWorkNamingHistory, None, 1)
        .unwrap();
    assert_eq!(page1, vec!["/00000000000000000000".to_owned()]);
    let page2 = reopened
        .page_complete_field_keys(
            ColdHistoryField::EngramWorkNamingHistory,
            Some(&page1[0]),
            2,
        )
        .unwrap();
    assert_eq!(page2, vec!["/00000000000000000001".to_owned()]);
}

#[test]
fn cold_history_off_lock_races_failure_not_absence_rehydrate_and_operation_counts() {
    let temp = TestTempRoot::create("cold-history-races");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);
    let obs1 = sample_observation(
        temp.path(),
        "exec-race",
        "run-race",
        Some("run-race"),
        Some("proj-old"),
        Some("s-race"),
        None,
        None,
        "tool-race",
        true,
        vec![],
    );
    state_mutex
        .lock()
        .unwrap()
        .test_run_observations
        .insert("exec-race".to_owned(), obs1.clone());
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    let (shared, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(2, 4096, 16),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    let shared = Arc::new(shared);

    // 1. Racing replacement moving membership from `proj-old` -> `proj-new`
    //    while reader is off-lock between SQLite snapshot and publish.
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let hook_reached = Arc::new(Mutex::new(Some(reached_tx)));
    let hook_release = Arc::new(Mutex::new(Some(release_rx)));
    shared.set_off_lock_hook(Some(Arc::new(move |phase, attempt| {
        if phase == ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish && attempt == 0 {
            if let Some(tx) = hook_reached.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = hook_release.lock().unwrap().take() {
                wait_for_rendezvous(&rx, "replace-race release");
            }
        }
    })));

    let reader_store = shared.clone();
    let reader_handle = std::thread::spawn(move || {
        reader_store.query(&ColdHistoryQuery::ObsTerminalByProject(Some("proj-old")))
    });

    wait_for_rendezvous(&reached_rx, "replace-race reached hook");
    let mut obs_moved = obs1.clone();
    obs_moved.summary.project_id = Some("proj-new".to_owned());
    shared
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-race".to_owned(),
            serde_json::to_string(&obs_moved).unwrap(),
            true,
            [],
        )
        .unwrap();
    release_tx.send(()).unwrap();

    let race_result = reader_handle.join().unwrap().unwrap();
    shared.set_off_lock_hook(None);
    assert!(
        race_result.is_empty(),
        "stale snapshot must be retried and moved membership must be shadowed"
    );
    assert!(
        shared.lock_inner().operation_counts().stale_read_retries >= 1,
        "stale read retry must be recorded"
    );
    let moved_hits = shared
        .query(&ColdHistoryQuery::ObsTerminalByProject(Some("proj-new")))
        .unwrap();
    assert_eq!(moved_hits.len(), 1);
    assert_eq!(moved_hits[0].item_key, "/exec-race");

    // Commit moved row, evict it cleanly, and test racing explicit delete!
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    assert!(
        shared
            .lock_inner()
            .evict_clean_settled_key(ColdHistoryField::TestRunObservations, "/exec-race")
    );

    let (del_reached_tx, del_reached_rx) = mpsc::channel::<()>();
    let (del_release_tx, del_release_rx) = mpsc::channel::<()>();
    let dr1 = Arc::new(Mutex::new(Some(del_reached_tx)));
    let dr2 = Arc::new(Mutex::new(Some(del_release_rx)));
    shared.set_off_lock_hook(Some(Arc::new(move |phase, attempt| {
        if phase == ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish && attempt == 0 {
            if let Some(tx) = dr1.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = dr2.lock().unwrap().take() {
                wait_for_rendezvous(&rx, "delete-race release");
            }
        }
    })));
    let reader_store2 = shared.clone();
    let reader_handle2 = std::thread::spawn(move || {
        reader_store2.get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-race")
    });
    wait_for_rendezvous(&del_reached_rx, "delete-race reached hook");
    shared
        .lock_inner()
        .stage_logical_delete(ColdHistoryField::TestRunObservations, "/exec-race", true)
        .unwrap();
    del_release_tx.send(()).unwrap();
    let after_delete = reader_handle2.join().unwrap().unwrap();
    shared.set_off_lock_hook(None);
    assert!(
        after_delete.is_none(),
        "racing logical delete must be observed on retry and never publish stale row"
    );
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();

    // 2. Rehydrate-before-mutation on a cold settled row.
    shared
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-rehydrate".to_owned(),
            serde_json::to_string(&obs1).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    assert!(
        shared
            .lock_inner()
            .evict_clean_settled_key(ColdHistoryField::TestRunObservations, "/exec-rehydrate")
    );
    shared.lock_inner().reset_operation_counts();
    let mutated = shared
        .rehydrate_before_mutation(
            ColdHistoryField::TestRunObservations,
            "/exec-rehydrate",
            |current_json| {
                let mut row: TestRunCommandObservation =
                    serde_json::from_str(current_json.expect("cold row must be rehydrated"))?;
                row.observed_at = "2026-12-17T00:12:34Z".to_owned();
                Ok(Some(serde_json::to_string(&row)?))
            },
            [],
        )
        .unwrap();
    assert!(mutated);
    let rehydrate_ops = shared.lock_inner().operation_counts();
    assert_eq!(rehydrate_ops.rehydrations, 1);
    assert_eq!(rehydrate_ops.sqlite_probes, 1);
    assert_eq!(rehydrate_ops.touched_projections, 1);
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();

    // 3. Deterministic operation counts for idle hit vs single change:
    shared.lock_inner().reset_operation_counts();
    let idle_hit = shared
        .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-rehydrate")
        .unwrap()
        .expect("committed row is resident in settled LRU");
    let decoded_idle: TestRunCommandObservation =
        serde_json::from_str(&idle_hit.value_json).unwrap();
    assert_eq!(decoded_idle.observed_at, "2026-12-17T00:12:34Z");
    let idle_ops = shared.lock_inner().operation_counts();
    assert_eq!(idle_ops.sqlite_probes, 0);
    assert_eq!(idle_ops.touched_projections, 0);
    assert_eq!(idle_ops.locked_visits, 1);

    // 4. Delete of a brand-new row during its in-flight first insert (both
    //    commit and rollback paths): must NEVER resurrect the row or desync
    //    logical_total from durable header/entries.
    let obs_ephemeral_commit = sample_observation(
        temp.path(),
        "exec-ephemeral-commit",
        "run-eph-1",
        Some("run-eph-1"),
        Some("proj-eph"),
        Some("s-eph"),
        None,
        None,
        "tool-eph",
        true,
        vec![],
    );
    shared
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-ephemeral-commit".to_owned(),
            serde_json::to_string(&obs_ephemeral_commit).unwrap(),
            false,
            [],
        )
        .unwrap();
    let inflight_first_insert = shared.lock_inner().begin_persist_capture();
    // Delete the brand-new row BEFORE its first insert commits!
    shared
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-ephemeral-commit",
            false,
        )
        .unwrap();
    // Now the older first-insert capture actually commits to SQLite!
    write_cold_history_capture(&db_path, &shared, &inflight_first_insert, true, None).unwrap();
    // Tombstone MUST still be pinned and logical read MUST return None (never resurrected!).
    assert_eq!(shared.lock_inner().residency_counts().dirty_tombstones, 1);
    assert!(
        shared
            .get_by_physical_key(
                ColdHistoryField::TestRunObservations,
                "/exec-ephemeral-commit"
            )
            .unwrap()
            .is_none()
    );
    // Next persist deletes the row from SQLite and reconciles header total.
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    assert_eq!(shared.lock_inner().residency_counts().dirty_tombstones, 0);
    {
        let read_conn = open_sqlite_state_read_connection(&db_path).unwrap();
        assert!(
            read_unit_by_pk(
                &read_conn,
                ColdHistoryField::TestRunObservations,
                "/exec-ephemeral-commit"
            )
            .unwrap()
            .is_none()
        );
        // Full rebuild must succeed with zero header mismatch!
        let mut wconn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        let tx = wconn.transaction().unwrap();
        let rebuilt = crate::persist::cold_history::sqlite_index::rebuild_cold_history_index_in_tx(
            &tx,
            &ColdHistoryRebuildPinHints::default(),
            2,
        )
        .unwrap();
        assert!(rebuilt.rebuilt);
        tx.commit().unwrap();
    }

    // Rollback path for delete during in-flight first insert: tombstone is dropped cleanly!
    shared
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-ephemeral-abort".to_owned(),
            serde_json::to_string(&obs_ephemeral_commit).unwrap(),
            false,
            [],
        )
        .unwrap();
    let inflight_abort_capture = shared.lock_inner().begin_persist_capture();
    shared
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-ephemeral-abort",
            false,
        )
        .unwrap();
    assert_eq!(shared.lock_inner().residency_counts().dirty_tombstones, 1);
    shared
        .lock_inner()
        .abort_persist_commit(&inflight_abort_capture);
    assert_eq!(
        shared.lock_inner().residency_counts().dirty_entries,
        0,
        "aborted first-insert tombstone must be dropped cleanly"
    );

    // 5. Concurrent clean eviction during `remove_vec_ordinal_atomic` must
    //    succeed cleanly using captured resident suffix values!
    for idx in 0..3 {
        let s = EngramSourceSightingOwner(json!({"shift_evict_test": idx}));
        shared
            .lock_inner()
            .stage_upsert(
                ColdHistoryField::EngramSourceSightings,
                ColdHistoryField::physical_key_for_ordinal(idx),
                serde_json::to_string(&s).unwrap(),
                false,
                [],
            )
            .unwrap();
    }
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    // Make ordinal 1 cold (needs SQLite fetch) and ordinal 2 resident in settled LRU!
    let _ = shared
        .get_by_physical_key(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002",
        )
        .unwrap()
        .unwrap();
    let _ = shared.lock_inner().evict_clean_settled_key(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000001",
    );
    assert!(shared.lock_inner().is_resident(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000002"
    ));
    assert!(!shared.lock_inner().is_resident(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000001"
    ));

    let (shift_reached_tx, shift_reached_rx) = mpsc::channel::<()>();
    let (shift_release_tx, shift_release_rx) = mpsc::channel::<()>();
    let sr1 = Arc::new(Mutex::new(Some(shift_reached_tx)));
    let sr2 = Arc::new(Mutex::new(Some(shift_release_rx)));
    shared.set_off_lock_hook(Some(Arc::new(move |phase, attempt| {
        if phase == ColdHistoryOffLockHookPhase::BeforeSqliteSnapshot && attempt == 0 {
            if let Some(tx) = sr1.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = sr2.lock().unwrap().take() {
                wait_for_rendezvous(&rx, "vec-shift release");
            }
        }
    })));
    let shift_store = shared.clone();
    let shift_handle = std::thread::spawn(move || {
        shift_store.remove_vec_ordinal_atomic(ColdHistoryField::EngramSourceSightings, 0)
    });
    wait_for_rendezvous(&shift_reached_rx, "vec-shift reached hook");
    // Cleanly evict resident suffix ordinal 2 while shift is off-lock!
    assert!(shared.lock_inner().evict_clean_settled_key(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000002"
    ));
    shift_release_tx.send(()).unwrap();
    shift_handle
        .join()
        .unwrap()
        .expect("concurrent clean eviction during vector shift must not fail");
    shared.set_off_lock_hook(None);
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    assert_eq!(
        shared
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        2
    );
    let shifted_ord1 = shared
        .get_by_physical_key(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000001",
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&shifted_ord1.value_json).unwrap(),
        json!({"shift_evict_test": 2})
    );

    // 6. Advancing durable_generation via `note_durable_metadata_generation`
    //    after a non-cold metadata commit keeps cold reads aligned with 0 retries.
    {
        let mut conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        let next_gen = metadata_unit_generation(&conn).unwrap() + 1;
        let tx = conn.transaction().unwrap();
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'metadata_units_generation'",
            rusqlite::params![next_gen.to_string()],
        )
        .unwrap();
        crate::persist::cold_history::sqlite_index::write_cold_history_index_generation(
            &tx, next_gen,
        )
        .unwrap();
        tx.commit().unwrap();
        shared
            .lock_inner()
            .note_durable_metadata_generation(next_gen);
    }
    let _ = shared
        .lock_inner()
        .evict_clean_settled_key(ColdHistoryField::TestRunObservations, "/exec-rehydrate");
    shared.lock_inner().reset_operation_counts();
    let aligned_read = shared
        .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-rehydrate")
        .unwrap()
        .unwrap();
    assert_eq!(aligned_read.item_key, "/exec-rehydrate");
    assert_eq!(shared.lock_inner().operation_counts().stale_read_retries, 0);

    // 7. Failure is NEVER absence: broken/missing SQLite path returns StorageFailure.
    let missing_path = temp.path().join("nonexistent-dir").join("missing.sqlite");
    let broken_store =
        ColdHistorySharedStore::new(missing_path, ColdHistoryBudget::new(2, 4096, 16), 1);
    let point_err = broken_store
        .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-rehydrate")
        .unwrap_err();
    assert!(
        matches!(point_err, ColdHistoryError::StorageFailure(_)),
        "storage failure must never collapse to None: {point_err}"
    );
    let query_err = broken_store
        .query(&ColdHistoryQuery::ObsSummaryRun("run-race"))
        .unwrap_err();
    assert!(
        matches!(query_err, ColdHistoryError::StorageFailure(_)),
        "query storage failure must never collapse to empty vec: {query_err}"
    );
}

#[test]
fn cold_history_signed_zero_compacted_alias_current_restore_pin_shift_and_superseding_tombstone() {
    let temp = TestTempRoot::create("cold-history-edge-invariants");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);

    let store_a = sample_store(temp.path(), "edge-a.db", "proj-edge");

    // 1. Signed zero JSON number parity (`-0.0` == `+0.0`, while int `0` != `0.0`).
    let neg_zero_val: serde_json::Value = serde_json::from_str(r#"{"z": -0.0}"#).unwrap();
    let pos_zero_val: serde_json::Value = serde_json::from_str(r#"{"z": 0.0}"#).unwrap();
    let int_zero_val: serde_json::Value = serde_json::from_str(r#"{"z": 0}"#).unwrap();
    assert_eq!(neg_zero_val, pos_zero_val);
    assert_ne!(int_zero_val, pos_zero_val);
    assert_eq!(
        canonical_sighting_value_tag(&neg_zero_val),
        canonical_sighting_value_tag(&pos_zero_val),
        "-0.0 and +0.0 must hash to the same sighting tag bucket"
    );

    // 2. Compacted row whose embedded superseded observation (artifact = None)
    //    references an active run ID distinct from outer `summary.run_id`.
    let embedded_obs_no_artifact = sample_observation(
        temp.path(),
        "exec-embedded-alias",
        "run-embedded-active-alias",
        None,
        Some("proj-edge"),
        Some("s-edge"),
        None,
        None,
        "tool-edge",
        true,
        vec![],
    );
    let compacted_with_alias = sample_compacted(
        "run-cmp-outer-settled",
        None,
        vec![embedded_obs_no_artifact.clone()],
        &embedded_obs_no_artifact,
    );

    let active_reg_for_alias = sample_registration(
        "run-embedded-active-alias",
        "proj-edge",
        temp.path(),
        false,
        None,
        None,
    );
    let settled_naming = sample_naming_history(
        &store_a,
        "work-settled",
        "run-naming-settled",
        "claim-settled",
        1,
        true,
    );
    let unresolved_naming = sample_naming_history(
        &store_a,
        "work-unresolved",
        "run-naming-unresolved",
        "claim-unresolved",
        2,
        false,
    );

    {
        let mut inner = state_mutex.lock().unwrap();
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(neg_zero_val.clone()));
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(int_zero_val.clone()));
        inner
            .test_run_compacted
            .insert("exec-cmp-alias".to_owned(), compacted_with_alias);
        inner
            .test_run_registrations
            .insert("run-embedded-active-alias".to_owned(), active_reg_for_alias);
        inner
            .engram_work_naming_history
            .push(settled_naming.clone());
        inner
            .engram_work_naming_history
            .push(unresolved_naming.clone());
    }

    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    let mut pin_hints = ColdHistoryRebuildPinHints::default();
    pin_hints
        .unresolved_naming_works
        .insert((store_a.clone(), "work-unresolved".to_owned()));

    // First opener rebuilds the missing derived index.
    let (first_store, rebuild_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &pin_hints,
        2,
    )
    .unwrap();
    assert!(rebuild_report.rebuilt);
    assert!(
        rebuild_report
            .active_subset
            .get(&ColdHistoryField::TestRunCompacted)
            .is_some_and(|rows| rows.contains_key("/exec-cmp-alias")),
        "rebuild must include compacted row pinned via embedded artifact-less observation run alias"
    );

    // Indexed vs streaming sighting exact match for `+0.0` against stored `-0.0`
    // (and distinct from integer `0`).
    {
        let mut read_conn = open_sqlite_state_read_connection(&db_path).unwrap();
        let read_tx = read_conn.transaction().unwrap();
        let indexed_pos = find_sighting_exact_indexed(&read_tx, &pos_zero_val, 2).unwrap();
        let streaming_pos = find_sighting_exact_streaming(&read_tx, &pos_zero_val, 2).unwrap();
        assert_eq!(indexed_pos, vec!["/00000000000000000000".to_owned()]);
        assert_eq!(indexed_pos, streaming_pos);

        let indexed_int = find_sighting_exact_indexed(&read_tx, &int_zero_val, 2).unwrap();
        let streaming_int = find_sighting_exact_streaming(&read_tx, &int_zero_val, 2).unwrap();
        assert_eq!(indexed_int, vec!["/00000000000000000001".to_owned()]);
        assert_eq!(indexed_int, streaming_int);
    }
    let query_pos = first_store
        .query(&ColdHistoryQuery::SightingExact(&pos_zero_val))
        .unwrap();
    assert_eq!(query_pos.len(), 1);
    assert_eq!(query_pos[0].item_key, "/00000000000000000000");

    // 3. `ensure_cold_history_index_in_tx` on an already-`Current` index (the
    //    exact second-opener path in concurrent `open_or_rebuild`) must restore
    //    the identical active subset (including compacted embedded alias & hints)
    //    with zero history scan.
    {
        let mut conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        let current_report = ensure_cold_history_index_in_tx(&tx, &pin_hints, 2).unwrap();
        assert!(!current_report.rebuilt);
        assert_eq!(current_report.rows_streamed, 0);
        assert_eq!(
            current_report.active_subset, rebuild_report.active_subset,
            "Current-index restore in ensure_cold_history_index_in_tx must match full rebuild active_subset exactly"
        );
    }

    // 4. Vector ordinal shift pin preservation & live-reader pin guard under
    //    zero settled budget (`max_settled_entries == 0`).
    assert!(
        first_store.lock_inner().is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000001"
        ),
        "unresolved naming row at ordinal 1 starts pinned in active_rows"
    );
    // Live reader pin on shifted suffix ordinal 1 must reject shift cleanly.
    first_store.lock_inner().acquire_live_reader_pin(
        ColdHistoryField::EngramWorkNamingHistory,
        "/00000000000000000001",
    );
    let pinned_err = first_store
        .remove_vec_ordinal_atomic(ColdHistoryField::EngramWorkNamingHistory, 0)
        .unwrap_err();
    assert!(
        matches!(pinned_err, ColdHistoryError::InvalidOperation(_)),
        "vector shift with live reader pin on shifted suffix must return InvalidOperation, got: {pinned_err}"
    );
    first_store.lock_inner().release_live_reader_pin(
        ColdHistoryField::EngramWorkNamingHistory,
        "/00000000000000000001",
    );

    // Shift ordinal 1 (unresolved/pinned) into ordinal 0 and commit under 0 settled budget!
    first_store
        .remove_vec_ordinal_atomic(ColdHistoryField::EngramWorkNamingHistory, 0)
        .unwrap();
    commit_cold_history_capture(&db_path, &first_store, true, None).unwrap();
    assert_eq!(
        first_store
            .lock_inner()
            .logical_total(ColdHistoryField::EngramWorkNamingHistory),
        1
    );
    assert!(
        first_store.lock_inner().is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000"
        ),
        "shifted unresolved naming row at ordinal 0 must keep its pin and stay in active_rows under zero settled budget"
    );
    // Append a settled naming row at ordinal 1, commit, then remove pinned ordinal 0:
    // removed ordinal 0's pin must NOT bleed onto the settled row shifted from ordinal 1 -> 0!
    first_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000001".to_owned(),
            serde_json::to_string(&settled_naming).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &first_store, true, None).unwrap();
    first_store
        .remove_vec_ordinal_atomic(ColdHistoryField::EngramWorkNamingHistory, 0)
        .unwrap();
    commit_cold_history_capture(&db_path, &first_store, true, None).unwrap();
    assert!(
        !first_store.lock_inner().is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000"
        ),
        "removed ordinal 0's pin must not bleed onto the settled row shifted into ordinal 0"
    );

    // 5. Superseding tombstone after durable delete commits:
    //    durable row -> delete -> capture -> reinsert -> delete -> complete_persist_commit(first_delete)
    //    must retire the redundant tombstone cleanly instead of leaving dirty state forever.
    let obs_superseded = sample_observation(
        temp.path(),
        "exec-supersede-del",
        "run-sup-del",
        Some("run-sup-del"),
        Some("proj-edge"),
        Some("s-edge"),
        None,
        None,
        "tool-edge",
        true,
        vec![],
    );
    let obs_superseded_json = serde_json::to_string(&obs_superseded).unwrap();
    first_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-supersede-del".to_owned(),
            obs_superseded_json.clone(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &first_store, true, None).unwrap();
    assert_eq!(
        first_store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        1
    );

    // Delete durable row, capture the delete in flight...
    first_store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-supersede-del",
            true,
        )
        .unwrap();
    let inflight_delete_capture = first_store.lock_inner().begin_persist_capture();

    // ...then reinsert and delete again BEFORE the captured delete commits!
    first_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-supersede-del".to_owned(),
            obs_superseded_json,
            false,
            [],
        )
        .unwrap();
    first_store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-supersede-del",
            true,
        )
        .unwrap();
    assert_eq!(
        first_store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        0
    );

    // Commit the original in-flight delete to SQLite and notify resident store.
    write_cold_history_capture(&db_path, &first_store, &inflight_delete_capture, true, None)
        .unwrap();

    let after_counts = first_store.lock_inner().residency_counts();
    assert_eq!(
        after_counts.dirty_entries, 0,
        "superseding tombstone must be retired cleanly once durable delete commits"
    );
    assert_eq!(after_counts.dirty_tombstones, 0);
    assert_eq!(
        first_store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        0
    );
    assert!(
        first_store
            .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-supersede-del")
            .unwrap()
            .is_none()
    );
    let next_capture = first_store.lock_inner().begin_persist_capture();
    assert!(
        next_capture
            .omitted_fields
            .contains(&ColdHistoryField::TestRunObservations),
        "retired tombstone must leave field completely clean on next persist capture"
    );
}

#[test]
fn cold_history_overlapping_captures_tail_reader_pin_cancel_pins_and_vec_bounds() {
    let temp = TestTempRoot::create("cold-history-capture-pin-bounds");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    let (store, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    // 1. Overlapping persist captures on a brand-new map entry:
    //    insert A -> capture A -> replace with B -> capture B -> delete ->
    //    abort B (must NOT drop tombstone while A is still in flight) ->
    //    commit A (must retain durable delete obligation) ->
    //    persist durable delete -> reopen with zero history scan -> row absent!
    let obs_a = sample_observation(
        temp.path(),
        "exec-overlap-a",
        "run-overlap",
        Some("run-overlap"),
        Some("proj-overlap"),
        Some("s-overlap"),
        None,
        None,
        "tool-overlap",
        true,
        vec![],
    );
    let mut obs_b = obs_a.clone();
    obs_b.observed_at = "2026-12-17T01:02:03Z".to_owned();

    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-overlap-a".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [ColdHistoryPinKind::Wait],
        )
        .unwrap();
    let cap_a = store.lock_inner().begin_persist_capture();

    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-overlap-a".to_owned(),
            serde_json::to_string(&obs_b).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_b = store.lock_inner().begin_persist_capture();

    store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-overlap-a",
            false,
        )
        .unwrap();
    assert_eq!(
        store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        0
    );

    // Abort B: A is still in flight, so tombstone MUST remain!
    store.lock_inner().abort_persist_commit(&cap_b);
    assert_eq!(
        store.lock_inner().residency_counts().dirty_tombstones,
        1,
        "aborting B must not release tombstone while capture A is still in flight"
    );

    // Commit A: A lands in SQLite, so tombstone MUST stay with durable delete obligation!
    write_cold_history_capture(&db_path, &store, &cap_a, true, None).unwrap();
    assert_eq!(
        store.lock_inner().residency_counts().dirty_tombstones,
        1,
        "committing A after delete must retain durable delete obligation"
    );
    assert!(
        store
            .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-overlap-a")
            .unwrap()
            .is_none(),
        "logical read must keep deleted key hidden while durable delete is pending"
    );

    // Persist the durable delete and verify clean settlement + reopen without scan.
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 0);
    assert_eq!(store.lock_inner().residency_counts().dirty_tombstones, 0);
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunObservations),
        0
    );
    let (reopened, reopen_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!reopen_report.rebuilt);
    assert_eq!(reopen_report.rows_streamed, 0);
    assert_eq!(
        reopened
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        0
    );
    assert!(
        reopened
            .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-overlap-a")
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .query(&ColdHistoryQuery::ObsSummaryRun("run-overlap"))
            .unwrap()
            .is_empty()
    );

    // Both-abort path: abort B then abort A -> tombstone and owned pins drop cleanly.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-overlap-both-abort".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [ColdHistoryPinKind::Wait],
        )
        .unwrap();
    let cap_abort_a = store.lock_inner().begin_persist_capture();
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-overlap-both-abort".to_owned(),
            serde_json::to_string(&obs_b).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_abort_b = store.lock_inner().begin_persist_capture();
    store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-overlap-both-abort",
            false,
        )
        .unwrap();
    store.lock_inner().abort_persist_commit(&cap_abort_b);
    assert_eq!(store.lock_inner().residency_counts().dirty_tombstones, 1);
    store.lock_inner().abort_persist_commit(&cap_abort_a);
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 0);
    assert_eq!(store.lock_inner().residency_counts().dirty_tombstones, 0);
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunObservations),
        0
    );

    // Multiple captures of the SAME version settle only when the last owner finishes.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-dup-capture".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [],
        )
        .unwrap();
    let dup_cap1 = store.lock_inner().begin_persist_capture();
    let dup_cap2 = store.lock_inner().begin_persist_capture();
    write_cold_history_capture(&db_path, &store, &dup_cap1, true, None).unwrap();
    assert_eq!(
        store.lock_inner().residency_counts().dirty_entries,
        1,
        "first capture of duplicate version must keep dirty entry until last owner resolves"
    );
    store.lock_inner().abort_persist_commit(&dup_cap2);
    assert_eq!(
        store.lock_inner().residency_counts().dirty_entries,
        0,
        "aborting second duplicate capture after first committed settles entry cleanly"
    );

    // Late settlement of older capture A must NEVER delete or prematurely settle newer entry B.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-late-settle".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [],
        )
        .unwrap();
    let late_cap_a = store.lock_inner().begin_persist_capture();
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-late-settle".to_owned(),
            serde_json::to_string(&obs_b).unwrap(),
            false,
            [],
        )
        .unwrap();
    let late_cap_b = store.lock_inner().begin_persist_capture();
    // Newer capture B commits first at G, then older capture A overwrites SQLite at G+1.
    let gen_b =
        write_cold_history_capture_to_sqlite(&db_path, &late_cap_b, true, None, false).unwrap();
    let gen_a =
        write_cold_history_capture_to_sqlite(&db_path, &late_cap_a, true, None, true).unwrap();
    assert!(gen_a > gen_b);
    // Deliver callbacks out of commit order: higher-generation A(G+1) arrives
    // BEFORE lower-generation B(G). B's lower-generation callback must NOT mark
    // B clean while SQLite holds A!
    store
        .lock_inner()
        .complete_persist_commit(gen_a, &late_cap_a);
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 1);
    store
        .lock_inner()
        .complete_persist_commit(gen_b, &late_cap_b);
    // Re-delivering an already-reconciled capture_id is an idempotent no-op.
    store
        .lock_inner()
        .complete_persist_commit(gen_b, &late_cap_b);
    assert_eq!(
        store.lock_inner().residency_counts().dirty_entries,
        1,
        "lower-generation callback B(G) arriving after A(G+1) must keep newer B dirty for re-persistence"
    );
    let current_b = store
        .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-late-settle")
        .unwrap()
        .expect("newer B must still be present");
    let decoded_b: TestRunCommandObservation = serde_json::from_str(&current_b.value_json).unwrap();
    assert_eq!(decoded_b.observed_at, obs_b.observed_at);
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 0);
    {
        let (reopened_b, _) = ColdHistorySharedStore::open_or_rebuild(
            db_path.clone(),
            ColdHistoryBudget::new(0, 0, 0),
            &ColdHistoryRebuildPinHints::default(),
            2,
        )
        .unwrap();
        let persisted = reopened_b
            .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-late-settle")
            .unwrap()
            .expect("newer B must be durable in SQLite on zero-budget reopen");
        let persisted_b: TestRunCommandObservation =
            serde_json::from_str(&persisted.value_json).unwrap();
        assert_eq!(persisted_b.observed_at, obs_b.observed_at);
    }

    // 2. Pre-capture cancellation clears owned `state.pins` without leaking
    //    pins on reused or distinct keys and without tearing down live_reader_pins.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-cancel-reuse".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [ColdHistoryPinKind::Wait],
        )
        .unwrap();
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunObservations),
        1
    );
    store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-cancel-reuse",
            false,
        )
        .unwrap();
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 0);
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunObservations),
        0,
        "pre-capture cancellation must drop owned pins alongside dirty upsert"
    );
    // Reusing the same key for an unpinned settled row under zero settled budget
    // must NOT inherit the cancelled pin.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-cancel-reuse".to_owned(),
            serde_json::to_string(&obs_b).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert!(
        !store
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunObservations, "/exec-cancel-reuse"),
        "reused key must not inherit cancelled row pin into active residency"
    );

    // Distinct cancelled key + active live reader pin: owned pin clears while
    // live reader pin stays intact until the reader releases it.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-cancel-live-reader".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [ColdHistoryPinKind::ActiveRun],
        )
        .unwrap();
    store.lock_inner().acquire_live_reader_pin(
        ColdHistoryField::TestRunObservations,
        "/exec-cancel-live-reader",
    );
    store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-cancel-live-reader",
            false,
        )
        .unwrap();
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunObservations),
        0
    );
    assert_eq!(
        store
            .lock_inner()
            .live_reader_pin_count(ColdHistoryField::TestRunObservations),
        1,
        "pre-capture cancellation must not tear down active live reader pins"
    );
    store.lock_inner().release_live_reader_pin(
        ColdHistoryField::TestRunObservations,
        "/exec-cancel-live-reader",
    );
    assert_eq!(
        store
            .lock_inner()
            .live_reader_pin_count(ColdHistoryField::TestRunObservations),
        0
    );

    // 3. Direct vector tail delete live-reader pin guard and `stage_upsert`
    //    vector ordinal bounds validation.
    for idx in 0..2 {
        let s = EngramSourceSightingOwner(json!({"vec_bounds_item": idx}));
        store
            .lock_inner()
            .stage_upsert(
                ColdHistoryField::EngramSourceSightings,
                ColdHistoryField::physical_key_for_ordinal(idx),
                serde_json::to_string(&s).unwrap(),
                false,
                [],
            )
            .unwrap();
    }
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();

    // Invalid key, gap ordinal, and wrong `existed_durably` on existing or append
    // must all return InvalidOperation with zero mutation.
    let s_extra = EngramSourceSightingOwner(json!({"vec_bounds_item": 99}));
    let s_extra_json = serde_json::to_string(&s_extra).unwrap();
    for (bad_key, bad_existed, label) in [
        ("/not-a-vec-ordinal", false, "non-ordinal vector key"),
        (
            "/00000000000000000003",
            false,
            "gap ordinal > logical_total",
        ),
        (
            "/00000000000000000001",
            false,
            "existing ordinal with existed_durably=false",
        ),
        (
            "/00000000000000000002",
            true,
            "append ordinal with existed_durably=true",
        ),
    ] {
        let err = store
            .lock_inner()
            .stage_upsert(
                ColdHistoryField::EngramSourceSightings,
                bad_key.to_owned(),
                s_extra_json.clone(),
                bad_existed,
                [],
            )
            .unwrap_err();
        assert!(
            matches!(err, ColdHistoryError::InvalidOperation(_)),
            "{label} must fail with InvalidOperation, got: {err}"
        );
        assert_eq!(
            store
                .lock_inner()
                .logical_total(ColdHistoryField::EngramSourceSightings),
            2,
            "{label} must not mutate logical_total"
        );
        assert_eq!(
            store.lock_inner().residency_counts().dirty_entries,
            0,
            "{label} must not leave partial dirty state"
        );
    }

    // Valid append at logical_total == 2, staged in-place update on ordinal 2,
    // and gap rejection at ordinal 4 while ordinal 2 is staged.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002".to_owned(),
            s_extra_json.clone(),
            false,
            [],
        )
        .unwrap();
    assert_eq!(
        store
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        3
    );
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002".to_owned(),
            serde_json::to_string(&EngramSourceSightingOwner(json!({"vec_bounds_item": 100})))
                .unwrap(),
            false,
            [],
        )
        .unwrap();
    assert_eq!(
        store
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        3
    );
    let staged_gap = store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000004".to_owned(),
            s_extra_json.clone(),
            false,
            [],
        )
        .unwrap_err();
    assert!(matches!(staged_gap, ColdHistoryError::InvalidOperation(_)));
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();

    // Pin tail ordinal 2 with live reader pin -> direct stage_logical_delete
    // and rehydrate_before_mutation delete both refuse with zero partial mutation ->
    // release pin -> delete tail -> append replacement at ordinal 2 without
    // inheriting any pin.
    store.lock_inner().acquire_live_reader_pin(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000002",
    );
    let direct_del_err = store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002",
            true,
        )
        .unwrap_err();
    assert!(
        matches!(direct_del_err, ColdHistoryError::InvalidOperation(_)),
        "pinned vector tail delete must return InvalidOperation, got: {direct_del_err}"
    );
    assert_eq!(
        store
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        3
    );
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 0);

    let rehydrate_del_err = store
        .rehydrate_before_mutation(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002",
            |_| Ok(None),
            [],
        )
        .unwrap_err();
    assert!(matches!(
        rehydrate_del_err,
        ColdHistoryError::InvalidOperation(_)
    ));
    assert_eq!(
        store
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        3
    );

    // Release live reader pin, delete tail, commit, and append new row at ordinal 2.
    store.lock_inner().release_live_reader_pin(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000002",
    );
    store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002",
            true,
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert_eq!(
        store
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        2
    );

    let replacement_tail = EngramSourceSightingOwner(json!({"vec_bounds_item": "replacement"}));
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002".to_owned(),
            serde_json::to_string(&replacement_tail).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert_eq!(
        store
            .lock_inner()
            .live_reader_pin_count(ColdHistoryField::EngramSourceSightings),
        0
    );
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::EngramSourceSightings),
        0
    );
    assert!(
        !store.lock_inner().is_resident(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000002"
        ),
        "replacement appended at freed tail ordinal must not inherit prior live-reader pin"
    );

    // 4. Owned pin detachment on durable delete before flush (both vector tail
    //    and map key), plus refusal preserving owned pins.
    let pinned_tail = EngramSourceSightingOwner(json!({"vec_pin_detach": "v1"}));
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000003".to_owned(),
            serde_json::to_string(&pinned_tail).unwrap(),
            false,
            [ColdHistoryPinKind::Wait],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert!(store.lock_inner().is_resident(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000003"
    ));

    // A refused tail delete (live reader pin active) must keep owned Wait pin intact.
    store.lock_inner().acquire_live_reader_pin(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000003",
    );
    assert!(matches!(
        store.lock_inner().stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000003",
            true,
        ),
        Err(ColdHistoryError::InvalidOperation(_))
    ));
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::EngramSourceSightings),
        1,
        "refused delete must not detach owned pins"
    );
    store.lock_inner().release_live_reader_pin(
        ColdHistoryField::EngramSourceSightings,
        "/00000000000000000003",
    );

    // Accepted tail delete detaches Wait pin immediately, so an unpinned
    // replacement appended before flush never inherits the deleted row's pin.
    store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000003",
            true,
        )
        .unwrap();
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::EngramSourceSightings),
        0
    );
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000003".to_owned(),
            serde_json::to_string(&EngramSourceSightingOwner(json!({"vec_pin_detach": "v2"})))
                .unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::EngramSourceSightings),
        0
    );
    assert!(
        !store.lock_inner().is_resident(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000003"
        ),
        "unpinned vector replacement appended over pre-flush tombstone must not inherit Wait pin"
    );

    // Same owned-pin detachment on map delete -> immediate unpinned reinsert before flush.
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-map-pin-detach".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [ColdHistoryPinKind::Wait],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-map-pin-detach",
            true,
        )
        .unwrap();
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-map-pin-detach".to_owned(),
            serde_json::to_string(&obs_b).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();
    assert_eq!(
        store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunObservations),
        0
    );
    assert!(
        !store.lock_inner().is_resident(
            ColdHistoryField::TestRunObservations,
            "/exec-map-pin-detach"
        ),
        "unpinned map replacement over pre-flush tombstone must not inherit Wait pin"
    );

    // 5. Contradictory `existed_durably = false` refused before mutation when
    //    clean residency or vector length proves durable existence (while
    //    staged reinsert over a tombstone remains legal).
    let (res_store, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(4, 16384, 64),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    // Rehydrate `/exec-map-pin-detach` into clean settled LRU.
    let _ = res_store
        .get_by_physical_key(
            ColdHistoryField::TestRunObservations,
            "/exec-map-pin-detach",
        )
        .unwrap()
        .unwrap();
    let total_before = res_store
        .lock_inner()
        .logical_total(ColdHistoryField::TestRunObservations);
    assert!(matches!(
        res_store.lock_inner().stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-map-pin-detach".to_owned(),
            serde_json::to_string(&obs_a).unwrap(),
            false,
            [],
        ),
        Err(ColdHistoryError::InvalidOperation(_))
    ));
    assert!(matches!(
        res_store.lock_inner().stage_logical_delete(
            ColdHistoryField::TestRunObservations,
            "/exec-map-pin-detach",
            false,
        ),
        Err(ColdHistoryError::InvalidOperation(_))
    ));
    assert_eq!(
        res_store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        total_before
    );
    assert_eq!(res_store.lock_inner().residency_counts().dirty_entries, 0);
    // Non-dirty vector tail with existed_durably=false is also refused with zero mutation.
    let vec_total_before = res_store
        .lock_inner()
        .logical_total(ColdHistoryField::EngramSourceSightings);
    let tail_key = ColdHistoryField::physical_key_for_ordinal(vec_total_before - 1);
    assert!(matches!(
        res_store.lock_inner().stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            &tail_key,
            false,
        ),
        Err(ColdHistoryError::InvalidOperation(_))
    ));
    assert_eq!(
        res_store
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        vec_total_before
    );
    assert_eq!(res_store.lock_inner().residency_counts().dirty_entries, 0);

    // 6. Predecessor-bound vector tail truncation prevents an older capture A
    //    from deleting newer durable ordinals (len 1 -> len 2) OR a same-length
    //    replacement (len 1 -> len 1), while valid truncation succeeds atomically.
    let trunc_temp = TestTempRoot::create("cold-history-vec-truncate-guard");
    let trunc_db = trunc_temp.path().join("termal.sqlite");
    let trunc_mutex = init_sqlite_state_and_mutex(&trunc_db);
    let mut trunc_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut trunc_cache, &trunc_db, &trunc_mutex);

    let (trunc_store, _) = ColdHistorySharedStore::open_or_rebuild(
        trunc_db.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    // Grown length: len 1 -> delete ord 0 capture A -> append ord 0 & ord 1 -> commit B -> late A.
    let s0_orig = EngramSourceSightingOwner(json!({"trunc_case": "orig-0"}));
    let s0_new = EngramSourceSightingOwner(json!({"trunc_case": "new-0"}));
    let s1_new = EngramSourceSightingOwner(json!({"trunc_case": "new-1"}));
    trunc_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000".to_owned(),
            serde_json::to_string(&s0_orig).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&trunc_db, &trunc_store, true, None).unwrap();

    trunc_store
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000",
            true,
        )
        .unwrap();
    let stale_trunc_cap_a = trunc_store.lock_inner().begin_persist_capture();

    trunc_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000".to_owned(),
            serde_json::to_string(&s0_new).unwrap(),
            false,
            [],
        )
        .unwrap();
    trunc_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000001".to_owned(),
            serde_json::to_string(&s1_new).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_b_grow = trunc_store.lock_inner().begin_persist_capture();
    write_cold_history_capture(&trunc_db, &trunc_store, &cap_b_grow, true, None).unwrap();

    // Attempt late commit of stale truncating capture A — MUST fail stale both
    // with its captured predecessor AND even if a caller passes the live DB predecessor!
    assert!(
        write_cold_history_capture_to_sqlite(&trunc_db, &stale_trunc_cap_a, true, None, true)
            .is_err(),
        "stale vector truncation patch must refuse fail_stale even if outer capture predecessor is refreshed"
    );
    assert!(
        write_cold_history_capture(&trunc_db, &trunc_store, &stale_trunc_cap_a, true, None)
            .is_err(),
        "stale vector truncation capture must refuse fail_stale on predecessor/length mismatch"
    );

    // Zero-budget reopen proves BOTH ordinal 0 (`new-0`) and ordinal 1 (`new-1`) survived intact!
    let (reopened_grow, grow_report) = ColdHistorySharedStore::open_or_rebuild(
        trunc_db.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!grow_report.rebuilt);
    assert_eq!(
        reopened_grow
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        2
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &reopened_grow
                .get_by_physical_key(
                    ColdHistoryField::EngramSourceSightings,
                    "/00000000000000000000"
                )
                .unwrap()
                .unwrap()
                .value_json
        )
        .unwrap(),
        s0_new.0
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &reopened_grow
                .get_by_physical_key(
                    ColdHistoryField::EngramSourceSightings,
                    "/00000000000000000001"
                )
                .unwrap()
                .unwrap()
                .value_json
        )
        .unwrap(),
        s1_new.0
    );

    // Valid truncation from current predecessor (`len 2 -> len 1`) succeeds atomically.
    reopened_grow
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000001",
            true,
        )
        .unwrap();
    commit_cold_history_capture(&trunc_db, &reopened_grow, true, None).unwrap();
    let (reopened_after_trunc, after_trunc_report) = ColdHistorySharedStore::open_or_rebuild(
        trunc_db.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!after_trunc_report.rebuilt);
    assert_eq!(
        reopened_after_trunc
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        1
    );
    assert!(
        reopened_after_trunc
            .get_by_physical_key(
                ColdHistoryField::EngramSourceSightings,
                "/00000000000000000001"
            )
            .unwrap()
            .is_none()
    );
    assert!(
        reopened_after_trunc
            .query(&ColdHistoryQuery::SightingExact(&s1_new.0))
            .unwrap()
            .is_empty(),
        "truncated ordinal must be removed from derived index atomically"
    );

    // Same-length replacement (`len 1 -> len 1`) still rejects late truncating capture A!
    let s0_replaced = EngramSourceSightingOwner(json!({"trunc_case": "same-len-replacement"}));
    reopened_after_trunc
        .lock_inner()
        .stage_logical_delete(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000",
            true,
        )
        .unwrap();
    let stale_same_len_cap_a = reopened_after_trunc.lock_inner().begin_persist_capture();

    reopened_after_trunc
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::EngramSourceSightings,
            "/00000000000000000000".to_owned(),
            serde_json::to_string(&s0_replaced).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_b_same_len = reopened_after_trunc.lock_inner().begin_persist_capture();
    write_cold_history_capture(
        &trunc_db,
        &reopened_after_trunc,
        &cap_b_same_len,
        true,
        None,
    )
    .unwrap();

    // Even though durable length is still 1 == expected_old_len, predecessor generation advanced!
    assert!(
        write_cold_history_capture_to_sqlite(&trunc_db, &stale_same_len_cap_a, true, None, true)
            .is_err(),
        "same-length replacement must still reject stale truncating capture via predecessor generation"
    );
    assert!(
        write_cold_history_capture(
            &trunc_db,
            &reopened_after_trunc,
            &stale_same_len_cap_a,
            true,
            None
        )
        .is_err()
    );

    let (reopened_same_len, same_len_report) = ColdHistorySharedStore::open_or_rebuild(
        trunc_db.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!same_len_report.rebuilt);
    assert_eq!(
        reopened_same_len
            .lock_inner()
            .logical_total(ColdHistoryField::EngramSourceSightings),
        1
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &reopened_same_len
                .get_by_physical_key(
                    ColdHistoryField::EngramSourceSightings,
                    "/00000000000000000000"
                )
                .unwrap()
                .unwrap()
                .value_json
        )
        .unwrap(),
        s0_replaced.0
    );
}

#[test]
fn cold_history_equal_generation_noop_settlement_and_atomic_compaction_staging() {
    let temp = TestTempRoot::create("cold-history-noop-and-atomic-compaction");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    let (store, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    // 1a. Identical-bytes re-stage during in-flight capture settles cleanly on
    //     a verified equal-generation no-op write (forward callback order).
    let obs_x = sample_observation(
        temp.path(),
        "exec-noop-fwd",
        "run-noop-fwd",
        Some("run-noop-fwd"),
        Some("proj-noop"),
        Some("s-noop"),
        None,
        None,
        "tool-noop",
        true,
        vec![],
    );
    let obs_x_json = serde_json::to_string(&obs_x).unwrap();

    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-noop-fwd".to_owned(),
            obs_x_json.clone(),
            false,
            [],
        )
        .unwrap();
    let cap_a = store.lock_inner().begin_persist_capture();

    // Re-stage identical bytes before cap_a commits (new dirty version).
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-noop-fwd".to_owned(),
            obs_x_json.clone(),
            false,
            [],
        )
        .unwrap();

    let gen_a = write_cold_history_capture(&db_path, &store, &cap_a, true, None).unwrap();
    assert_eq!(
        store.lock_inner().residency_counts().dirty_entries,
        1,
        "re-staged identical version stays dirty until verified against durable SQLite"
    );

    // Fresh capture on exact predecessor `gen_a` runs through the real metadata
    // writer, matches identical bytes, and returns the exact same generation.
    let cap_b = store.lock_inner().begin_persist_capture();
    assert_eq!(cap_b.captured_durable_generation, gen_a);
    let gen_b = write_cold_history_capture(&db_path, &store, &cap_b, true, None).unwrap();
    assert_eq!(
        gen_b, gen_a,
        "verified identical-bytes write must be an equal-generation no-op"
    );
    assert_eq!(
        store.lock_inner().residency_counts().dirty_entries,
        0,
        "verified equal-generation no-op must settle the re-staged row under zero budget"
    );
    assert!(
        !store
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunObservations, "/exec-noop-fwd")
    );
    assert!(
        store
            .lock_inner()
            .begin_persist_capture()
            .omitted_fields
            .contains(&ColdHistoryField::TestRunObservations),
        "next capture must omit settled field"
    );
    let (reopened_fwd, fwd_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!fwd_report.rebuilt);
    assert_eq!(
        reopened_fwd
            .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-noop-fwd")
            .unwrap()
            .unwrap()
            .value_json,
        obs_x_json
    );

    // 1b. Reverse callback order for equal-generation no-op: verified newer
    //     no-op callback B(G) arrives BEFORE older A(G); A(G) must not regress
    //     highest_committed and the entry settles cleanly.
    let mut obs_rev = obs_x.clone();
    obs_rev.execution_id = "exec-noop-rev".to_owned();
    let obs_rev_json = serde_json::to_string(&obs_rev).unwrap();
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-noop-rev".to_owned(),
            obs_rev_json.clone(),
            false,
            [],
        )
        .unwrap();
    let rev_cap_a = store.lock_inner().begin_persist_capture();
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-noop-rev".to_owned(),
            obs_rev_json.clone(),
            false,
            [],
        )
        .unwrap();
    // Commit A to SQLite first without delivering its callback yet.
    let rev_gen_a =
        write_cold_history_capture_to_sqlite(&db_path, &rev_cap_a, true, None, false).unwrap();
    // Advance durable generation and capture fresh B on predecessor `rev_gen_a`.
    store
        .lock_inner()
        .note_durable_metadata_generation(rev_gen_a);
    let rev_cap_b = store.lock_inner().begin_persist_capture();
    assert_eq!(rev_cap_b.captured_durable_generation, rev_gen_a);
    let rev_gen_b =
        write_cold_history_capture_to_sqlite(&db_path, &rev_cap_b, true, None, false).unwrap();
    assert_eq!(rev_gen_b, rev_gen_a);

    // Deliver B(G) first, then A(G) second.
    store
        .lock_inner()
        .complete_persist_commit(rev_gen_b, &rev_cap_b);
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 1);
    store
        .lock_inner()
        .complete_persist_commit(rev_gen_a, &rev_cap_a);
    assert_eq!(
        store.lock_inner().residency_counts().dirty_entries,
        0,
        "reverse equal-generation callback order must settle cleanly without regressing version"
    );
    assert!(
        store
            .lock_inner()
            .begin_persist_capture()
            .omitted_fields
            .contains(&ColdHistoryField::TestRunObservations)
    );

    // 1c. Same-length DIFFERENT content must NOT be treated as no-op: real
    //     writer detects byte mismatch, bumps generation, and persists new bytes.
    let mut obs_same_len_1 = obs_x.clone();
    obs_same_len_1.execution_id = "exec-same-len".to_owned();
    obs_same_len_1.observed_at = "2026-12-17T00:00:11Z".to_owned();
    let mut obs_same_len_2 = obs_same_len_1.clone();
    obs_same_len_2.observed_at = "2026-12-17T00:00:22Z".to_owned();
    let json_1 = serde_json::to_string(&obs_same_len_1).unwrap();
    let json_2 = serde_json::to_string(&obs_same_len_2).unwrap();
    assert_eq!(json_1.len(), json_2.len());
    assert_ne!(json_1, json_2);

    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-same-len".to_owned(),
            json_1,
            false,
            [],
        )
        .unwrap();
    let sl_cap_a = store.lock_inner().begin_persist_capture();
    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-same-len".to_owned(),
            json_2.clone(),
            false,
            [],
        )
        .unwrap();
    let sl_gen_a = write_cold_history_capture(&db_path, &store, &sl_cap_a, true, None).unwrap();
    // Stale equal-generation callback without matching predecessor proof must
    // keep the newer dirty version unsettled.
    let mut unverified_cap = store.lock_inner().begin_persist_capture();
    unverified_cap.captured_durable_generation = sl_gen_a.saturating_sub(1);
    store
        .lock_inner()
        .complete_persist_commit(sl_gen_a, &unverified_cap);
    assert_eq!(
        store.lock_inner().residency_counts().dirty_entries,
        1,
        "equal-generation callback lacking matching predecessor proof must stay dirty"
    );
    // Real write persists the same-length different bytes and bumps generation.
    let sl_cap_b = store.lock_inner().begin_persist_capture();
    let sl_gen_b = write_cold_history_capture(&db_path, &store, &sl_cap_b, true, None).unwrap();
    assert!(sl_gen_b > sl_gen_a);
    assert_eq!(store.lock_inner().residency_counts().dirty_entries, 0);
    let (reopened_sl, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert_eq!(
        reopened_sl
            .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-same-len")
            .unwrap()
            .unwrap()
            .value_json,
        json_2
    );

    // 2. Atomic compaction staging: rejecting a later delete after a valid
    //    compacted upsert and valid earlier registration delete leaves rows,
    //    totals, indexes, pins, and the next persist capture untouched; a
    //    corrected retry then succeeds atomically.
    let cmp_temp = TestTempRoot::create("cold-history-atomic-compaction");
    let cmp_db = cmp_temp.path().join("termal.sqlite");
    let cmp_mutex = init_sqlite_state_and_mutex(&cmp_db);
    let mut cmp_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut cmp_cache, &cmp_db, &cmp_mutex);

    let (cmp_store, _) = ColdHistorySharedStore::open_or_rebuild(
        cmp_db.clone(),
        ColdHistoryBudget::new(4, 16384, 64),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    let reg = sample_registration(
        "run-cmp-atom",
        "proj-cmp-atom",
        cmp_temp.path(),
        true,
        None,
        None,
    );
    let obs = sample_observation(
        cmp_temp.path(),
        "exec-cmp-atom",
        "run-cmp-atom",
        Some("run-cmp-atom"),
        Some("proj-cmp-atom"),
        Some("s-cmp-atom"),
        None,
        None,
        "tool-cmp-atom",
        true,
        vec![],
    );
    let compacted = sample_compacted("run-cmp-atom", Some(reg.clone()), vec![obs.clone()], &obs);
    let compacted_json = serde_json::to_string(&compacted).unwrap();

    cmp_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-cmp-atom".to_owned(),
            serde_json::to_string(&reg).unwrap(),
            false,
            [ColdHistoryPinKind::Wait],
        )
        .unwrap();
    cmp_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-cmp-atom".to_owned(),
            serde_json::to_string(&obs).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&cmp_db, &cmp_store, true, None).unwrap();

    // Ensure observation is resident in clean settled LRU and registration is
    // pinned in active_rows.
    assert!(
        cmp_store
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunObservations, "/exec-cmp-atom")
    );
    assert_eq!(
        cmp_store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunRegistrations),
        1
    );

    // Direct map staging with unprefixed or empty physical keys must fail with
    // InvalidOperation before any mutation.
    for bad_key in ["exec-cmp-atom", ""] {
        assert!(matches!(
            cmp_store.lock_inner().stage_upsert(
                ColdHistoryField::TestRunCompacted,
                bad_key.to_owned(),
                compacted_json.clone(),
                false,
                [],
            ),
            Err(ColdHistoryError::InvalidOperation(_))
        ));
        assert!(matches!(
            cmp_store.lock_inner().stage_logical_delete(
                ColdHistoryField::TestRunObservations,
                bad_key,
                true,
            ),
            Err(ColdHistoryError::InvalidOperation(_))
        ));
    }

    // Rejected compaction: unprefixed proof key, empty physical proof key,
    // malformed final observation delete after valid steps, stale flag, and
    // conflicting duplicate deletes must all fail atomically with zero mutation.
    for (proof_key, reg_deletes, obs_deletes, label) in [
        (
            "exec-cmp-atom",
            vec![("/run-cmp-atom".to_owned(), true)],
            vec![("/exec-cmp-atom".to_owned(), true)],
            "unprefixed compacted proof key",
        ),
        (
            "",
            vec![("/run-cmp-atom".to_owned(), true)],
            vec![("/exec-cmp-atom".to_owned(), true)],
            "empty compacted proof key",
        ),
        (
            "/exec-cmp-atom",
            vec![("/run-cmp-atom".to_owned(), true)],
            vec![("exec-cmp-atom".to_owned(), true)],
            "unprefixed final observation delete key",
        ),
        (
            "/exec-cmp-atom",
            vec![("/run-cmp-atom".to_owned(), true)],
            vec![("".to_owned(), true)],
            "empty final observation delete key",
        ),
        (
            "/exec-cmp-atom",
            vec![("/run-cmp-atom".to_owned(), true)],
            vec![("/exec-cmp-atom".to_owned(), false)],
            "contradictory existed_durably=false on settled observation",
        ),
        (
            "/exec-cmp-atom",
            vec![("/run-cmp-atom".to_owned(), true)],
            vec![
                ("/exec-cmp-atom".to_owned(), true),
                ("/exec-cmp-atom".to_owned(), false),
            ],
            "conflicting duplicate observation deletes",
        ),
    ] {
        let err = cmp_store
            .lock_inner()
            .stage_compaction_replacement(
                proof_key.to_owned(),
                compacted_json.clone(),
                false,
                &reg_deletes,
                &obs_deletes,
            )
            .unwrap_err();
        assert!(
            !err.to_string().is_empty(),
            "{label} must be rejected cleanly"
        );
    }

    // Verify ZERO partial state mutation across all three fields, pins, indexes, and next capture.
    assert_eq!(
        cmp_store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunCompacted),
        0
    );
    assert_eq!(
        cmp_store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunRegistrations),
        1
    );
    assert_eq!(
        cmp_store
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        1
    );
    assert_eq!(cmp_store.lock_inner().residency_counts().dirty_entries, 0);
    assert_eq!(
        cmp_store.lock_inner().residency_counts().dirty_tombstones,
        0
    );
    assert_eq!(
        cmp_store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunRegistrations),
        1,
        "refused compaction must leave registration's owned Wait pin intact"
    );
    assert!(
        cmp_store
            .get_by_physical_key(ColdHistoryField::TestRunCompacted, "/exec-cmp-atom")
            .unwrap()
            .is_none()
    );
    assert!(
        cmp_store
            .query(&ColdHistoryQuery::CmpSummaryRun("run-cmp-atom"))
            .unwrap()
            .is_empty()
    );
    assert!(
        cmp_store
            .get_by_physical_key(ColdHistoryField::TestRunRegistrations, "/run-cmp-atom")
            .unwrap()
            .is_some()
    );
    assert!(
        cmp_store
            .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-cmp-atom")
            .unwrap()
            .is_some()
    );
    let untouched_capture = cmp_store.lock_inner().begin_persist_capture();
    assert!(
        untouched_capture
            .omitted_fields
            .contains(&ColdHistoryField::TestRunCompacted)
    );
    assert!(
        untouched_capture
            .omitted_fields
            .contains(&ColdHistoryField::TestRunRegistrations)
    );
    assert!(
        untouched_capture
            .omitted_fields
            .contains(&ColdHistoryField::TestRunObservations)
    );

    // Corrected retry succeeds atomically and persists cleanly on zero-budget reopen.
    cmp_store
        .lock_inner()
        .stage_compaction_replacement(
            "/exec-cmp-atom".to_owned(),
            compacted_json.clone(),
            false,
            &[("/run-cmp-atom".to_owned(), true)],
            &[("/exec-cmp-atom".to_owned(), true)],
        )
        .unwrap();
    commit_cold_history_capture(&cmp_db, &cmp_store, true, None).unwrap();
    let (reopened_cmp, cmp_report) = ColdHistorySharedStore::open_or_rebuild(
        cmp_db.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!cmp_report.rebuilt);
    assert_eq!(
        reopened_cmp
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunCompacted),
        1
    );
    assert_eq!(
        reopened_cmp
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunRegistrations),
        0
    );
    assert_eq!(
        reopened_cmp
            .lock_inner()
            .logical_total(ColdHistoryField::TestRunObservations),
        0
    );
    assert_eq!(
        reopened_cmp
            .get_by_physical_key(ColdHistoryField::TestRunCompacted, "/exec-cmp-atom")
            .unwrap()
            .unwrap()
            .value_json,
        compacted_json
    );
}

#[test]
fn cold_history_exact_sighting_snapshot_isolation_and_index_status_guards() {
    let temp = TestTempRoot::create("cold-history-sighting-snapshot-isolation");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);

    let other_val = json!({"sighting": "non-target-ordinal-0"});
    let target_val = json!({"sighting": "target-shifted-from-1-to-0"});
    let missing_val = json!({"sighting": "genuinely-absent"});

    {
        let mut inner = state_mutex.lock().unwrap();
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(other_val.clone()));
        inner
            .engram_source_sightings
            .push(EngramSourceSightingOwner(target_val.clone()));
    }
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    // 1. Before any derived index is built (`Absent`): indexed helper refuses
    //    explicitly with ColdHistoryIndexUnavailable(Absent) without rebuilding,
    //    while streaming helper works independently inside the same transaction.
    {
        let mut read_conn = open_sqlite_state_read_connection(&db_path).unwrap();
        let tx = read_conn.transaction().unwrap();
        let err = find_sighting_exact_indexed(&tx, &target_val, 1).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ColdHistoryIndexUnavailable>(),
            Some(&ColdHistoryIndexUnavailable(ColdHistoryIndexStatus::Absent)),
            "indexed sighting helper must refuse Absent index distinctly from empty result"
        );
        assert_eq!(
            cold_history_index_status(&tx).unwrap(),
            ColdHistoryIndexStatus::Absent,
            "refusal must not silently rebuild the index"
        );
        assert_eq!(
            find_sighting_exact_streaming(&tx, &target_val, 1).unwrap(),
            vec!["/00000000000000000001".to_owned()]
        );
    }

    // 2. Build Current derived index on WAL DB and verify true miss vs match.
    let (store, build_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        1,
    )
    .unwrap();
    assert!(build_report.rebuilt);
    {
        let mut read_conn = open_sqlite_state_read_connection(&db_path).unwrap();
        let tx = read_conn.transaction().unwrap();
        assert!(
            find_sighting_exact_indexed(&tx, &missing_val, 1)
                .unwrap()
                .is_empty(),
            "true miss on Current index must return Ok(empty)"
        );
    }

    // 3. Two-connection WAL snapshot isolation across committed ordinal shift 1 -> 0:
    //    Open reader transaction and establish its WAL snapshot with a real
    //    SQL read BEFORE connection 2 commits the shift.
    let mut reader_conn = open_sqlite_state_read_connection(&db_path).unwrap();
    {
        let reader_tx = reader_conn.transaction().unwrap();
        assert_eq!(
            read_field_header_total(&reader_tx, ColdHistoryField::EngramSourceSightings).unwrap(),
            2
        );
        assert!(matches!(
            cold_history_index_status(&reader_tx).unwrap(),
            ColdHistoryIndexStatus::Current { .. }
        ));

        // Connection 2 removes ordinal 0, shifting target from ordinal 1 -> 0,
        // and commits BOTH state_metadata_units and state_cold_history_index.
        store
            .remove_vec_ordinal_atomic(ColdHistoryField::EngramSourceSightings, 0)
            .unwrap();
        commit_cold_history_capture(&db_path, &store, true, None).unwrap();

        // Inside the pre-shift WAL snapshot, BOTH indexed and streaming helpers
        // observe the consistent pre-shift ordinal 1 with zero false negative.
        assert_eq!(
            find_sighting_exact_indexed(&reader_tx, &target_val, 1).unwrap(),
            vec!["/00000000000000000001".to_owned()]
        );
        assert_eq!(
            find_sighting_exact_streaming(&reader_tx, &target_val, 1).unwrap(),
            vec!["/00000000000000000001".to_owned()]
        );
    }

    // A fresh read transaction sees the post-shift ordinal 0 on both helpers
    // and a true miss for removed ordinal 0 (`other_val`).
    {
        let after_tx = reader_conn.transaction().unwrap();
        assert_eq!(
            read_field_header_total(&after_tx, ColdHistoryField::EngramSourceSightings).unwrap(),
            1
        );
        assert_eq!(
            find_sighting_exact_indexed(&after_tx, &target_val, 1).unwrap(),
            vec!["/00000000000000000000".to_owned()]
        );
        assert_eq!(
            find_sighting_exact_streaming(&after_tx, &target_val, 1).unwrap(),
            vec!["/00000000000000000000".to_owned()]
        );
        assert!(
            find_sighting_exact_indexed(&after_tx, &other_val, 1)
                .unwrap()
                .is_empty()
        );
    }

    // 4. Stale index (`NeedsRebuild { GenerationMismatch }`): indexed helper
    //    refuses explicitly while streaming helper still succeeds in the same tx.
    {
        let writer_conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        let next_gen = metadata_unit_generation(&writer_conn).unwrap() + 1;
        writer_conn
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'metadata_units_generation'",
                rusqlite::params![next_gen.to_string()],
            )
            .unwrap();
    }
    {
        let stale_tx = reader_conn.transaction().unwrap();
        let err = find_sighting_exact_indexed(&stale_tx, &target_val, 1).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ColdHistoryIndexUnavailable>(),
            Some(&ColdHistoryIndexUnavailable(
                ColdHistoryIndexStatus::NeedsRebuild {
                    reason: ColdHistoryRebuildReason::GenerationMismatch
                }
            )),
            "indexed sighting helper must refuse stale index distinctly from empty result"
        );
        assert_eq!(
            find_sighting_exact_streaming(&stale_tx, &target_val, 1).unwrap(),
            vec!["/00000000000000000000".to_owned()]
        );
    }
}

#[test]
fn cold_history_inherently_active_residency_zero_budget_reopen_compaction_and_late_callbacks() {
    let temp = TestTempRoot::create("cold-history-inherently-active-zero-budget");
    let db_path = temp.path().join("termal.sqlite");
    let _state_mutex = init_sqlite_state_and_mutex(&db_path);

    let zero_budget = ColdHistoryBudget::new(0, 0, 0);
    let (store, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        zero_budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    // 1. Inherently active registration (pending native completion) staged with
    //    NO caller-supplied pins MUST stay active across commit under budget 0
    //    without fabricating an owned manual pin.
    let reg_active = sample_registration(
        "run-inherent-active",
        "proj-a",
        temp.path(),
        false,
        None,
        None,
    );
    let reg_settled = sample_registration(
        "run-inherent-active",
        "proj-a",
        temp.path(),
        true,
        None,
        None,
    );
    let reg_active_json = serde_json::to_string(&reg_active).unwrap();
    let reg_settled_json = serde_json::to_string(&reg_settled).unwrap();

    store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active".to_owned(),
            reg_active_json.clone(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();

    {
        let mut guard = store.lock_inner();
        let counts = guard.residency_counts();
        assert_eq!(counts.dirty_entries, 0);
        assert_eq!(counts.active_entries, 1);
        assert_eq!(counts.settled_entries, 0);
        assert_eq!(
            guard.owned_pin_count(ColdHistoryField::TestRunRegistrations),
            0,
            "inherent activity must not be converted into a manual pin"
        );
        assert!(guard.is_resident(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active"
        ));
        // Unpin, live-reader pin release, and direct evict must all keep the
        // inherently active row resident.
        guard.unpin_key(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active",
            ColdHistoryPinKind::ActiveRun,
        );
        guard.acquire_live_reader_pin(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active",
        );
        guard.release_live_reader_pin(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active",
        );
        assert!(!guard.evict_clean_settled_key(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active"
        ));
        assert_eq!(guard.residency_counts().active_entries, 1);
    }

    // 2. Compaction replacement (empty caller pin list) under zero settled
    //    budget: an inherently active compacted proof stays active while a
    //    settled compacted proof evicts from RAM yet stays readable in SQLite.
    let obs_settled = sample_observation(
        temp.path(),
        "exec-cmp-settled",
        "run-cmp-settled",
        Some("run-cmp-settled"),
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let cmp_active_reg =
        sample_registration("run-cmp-active", "proj-a", temp.path(), false, None, None);
    let cmp_active = sample_compacted("run-cmp-active", Some(cmp_active_reg), vec![], &obs_settled);
    let cmp_active_settled = sample_compacted("run-cmp-active", None, vec![], &obs_settled);
    let cmp_settled = sample_compacted("run-cmp-settled", None, vec![], &obs_settled);

    store
        .lock_inner()
        .stage_compaction_replacement(
            "/run-cmp-active".to_owned(),
            serde_json::to_string(&cmp_active).unwrap(),
            false,
            &[],
            &[],
        )
        .unwrap();
    store
        .lock_inner()
        .stage_compaction_replacement(
            "/run-cmp-settled".to_owned(),
            serde_json::to_string(&cmp_settled).unwrap(),
            false,
            &[],
            &[],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();

    let live_counts_before_reopen = store.lock_inner().residency_counts();
    assert_eq!(live_counts_before_reopen.dirty_entries, 0);
    assert_eq!(live_counts_before_reopen.active_entries, 2);
    assert_eq!(live_counts_before_reopen.settled_entries, 0);
    assert!(
        store
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-active")
    );
    assert!(
        !store
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-settled"),
        "settled compacted proof must evict under zero settled budget"
    );
    assert!(
        store
            .get_by_physical_key(ColdHistoryField::TestRunCompacted, "/run-cmp-settled")
            .unwrap()
            .is_some(),
        "evicted settled compacted proof must remain accessible from SQLite"
    );

    // 3. Reopening the exact unchanged DB matches live residency parity without
    //    fabricating manual pins for inherently active rows.
    let (reopened, reopen_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        zero_budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!reopen_report.rebuilt);
    let reopened_counts = reopened.lock_inner().residency_counts();
    assert_eq!(reopened_counts.active_entries, 2);
    assert_eq!(
        reopened_counts.active_bytes,
        live_counts_before_reopen.active_bytes
    );
    assert_eq!(
        reopened_counts.active_memberships,
        live_counts_before_reopen.active_memberships
    );
    assert_eq!(reopened_counts.settled_entries, 0);
    assert_eq!(
        reopened
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunRegistrations),
        0
    );
    assert_eq!(
        reopened
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunCompacted),
        0
    );

    // 4. Transition active -> settled WITH an explicit pin preserves the pin
    //    and exact accounting (no double counting); releasing the final pin
    //    removes it from RAM while keeping it accessible in SQLite.
    reopened
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active".to_owned(),
            reg_settled_json.clone(),
            true,
            [ColdHistoryPinKind::PendingVerification],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &reopened, true, None).unwrap();

    {
        let guard = reopened.lock_inner();
        let counts = guard.residency_counts();
        assert_eq!(counts.dirty_entries, 0);
        assert_eq!(counts.active_entries, 2);
        assert_eq!(counts.settled_entries, 0);
        assert_eq!(
            guard.owned_pin_count(ColdHistoryField::TestRunRegistrations),
            1
        );
        assert!(guard.is_resident(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active"
        ));
    }

    reopened.lock_inner().unpin_key(
        ColdHistoryField::TestRunRegistrations,
        "/run-inherent-active",
        ColdHistoryPinKind::PendingVerification,
    );
    {
        let guard = reopened.lock_inner();
        let counts = guard.residency_counts();
        assert_eq!(counts.active_entries, 1);
        assert_eq!(counts.settled_entries, 0);
        assert!(!guard.is_resident(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active"
        ));
    }
    let read_back_reg = reopened
        .get_by_physical_key(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active",
        )
        .unwrap()
        .expect("evicted settled registration must stay readable in SQLite");
    assert!(!read_back_reg.inherently_active);
    assert!(
        !reopened.lock_inner().is_resident(
            ColdHistoryField::TestRunRegistrations,
            "/run-inherent-active"
        ),
        "cold read of settled row under zero budget must bypass settled LRU"
    );

    // 5. Transition active -> settled WITHOUT explicit pins on the reopened
    //    compacted proof automatically evicts on commit with no manual unpin.
    reopened
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunCompacted,
            "/run-cmp-active".to_owned(),
            serde_json::to_string(&cmp_active_settled).unwrap(),
            true,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &reopened, true, None).unwrap();
    {
        let guard = reopened.lock_inner();
        let counts = guard.residency_counts();
        assert_eq!(counts.active_entries, 0);
        assert_eq!(counts.active_bytes, 0);
        assert_eq!(counts.active_memberships, 0);
        assert_eq!(counts.settled_entries, 0);
        assert!(!guard.is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-active"));
    }
    assert!(
        reopened
            .get_by_physical_key(ColdHistoryField::TestRunCompacted, "/run-cmp-active")
            .unwrap()
            .is_some()
    );

    // 6. Late callback protection in both directions:
    //    (a) active v1 capture completes/aborts AFTER settled v2 commits -> stays settled (evicted).
    //    (b) settled v1 capture completes/aborts AFTER active v2 commits -> stays active (resident).
    let reg_late_active =
        sample_registration("run-late-a2s", "proj-a", temp.path(), false, None, None);
    let reg_late_settled =
        sample_registration("run-late-a2s", "proj-a", temp.path(), true, None, None);
    reopened
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-late-a2s".to_owned(),
            serde_json::to_string(&reg_late_active).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_v1_active = reopened.lock_inner().begin_persist_capture();
    reopened
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-late-a2s".to_owned(),
            serde_json::to_string(&reg_late_settled).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_v2_settled = reopened.lock_inner().begin_persist_capture();
    let gen_v2 =
        write_cold_history_capture(&db_path, &reopened, &cap_v2_settled, true, None).unwrap();
    // Late v1 callback arrives with older generation or abort: must NOT re-classify v2 as active.
    reopened
        .lock_inner()
        .complete_persist_commit(gen_v2.saturating_sub(1), &cap_v1_active);
    assert_eq!(reopened.lock_inner().residency_counts().dirty_entries, 0);
    assert_eq!(reopened.lock_inner().residency_counts().active_entries, 0);
    assert!(
        !reopened
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunRegistrations, "/run-late-a2s")
    );
    assert!(
        reopened
            .get_by_physical_key(ColdHistoryField::TestRunRegistrations, "/run-late-a2s")
            .unwrap()
            .is_some()
    );

    // Reverse direction: settled v1 capture aborts AFTER active v2 commits -> stays active.
    let reg_rev_settled =
        sample_registration("run-late-s2a", "proj-a", temp.path(), true, None, None);
    let reg_rev_active =
        sample_registration("run-late-s2a", "proj-a", temp.path(), false, None, None);
    reopened
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-late-s2a".to_owned(),
            serde_json::to_string(&reg_rev_settled).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_rev_v1 = reopened.lock_inner().begin_persist_capture();
    reopened
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-late-s2a".to_owned(),
            serde_json::to_string(&reg_rev_active).unwrap(),
            false,
            [],
        )
        .unwrap();
    let cap_rev_v2 = reopened.lock_inner().begin_persist_capture();
    write_cold_history_capture(&db_path, &reopened, &cap_rev_v2, true, None).unwrap();
    reopened.lock_inner().abort_persist_commit(&cap_rev_v1);
    assert_eq!(reopened.lock_inner().residency_counts().dirty_entries, 0);
    assert_eq!(reopened.lock_inner().residency_counts().active_entries, 1);
    assert!(
        reopened
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunRegistrations, "/run-late-s2a")
    );
}

#[test]
fn cold_history_stream_complete_field_pre_emission_retry_and_mid_stream_invalidation() {
    let temp = TestTempRoot::create("cold-history-stream-pre-emit-retry");
    let db_path = temp.path().join("termal.sqlite");
    let _state_mutex = init_sqlite_state_and_mutex(&db_path);

    let (store, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        ColdHistoryBudget::new(8, 32 * 1024, 128),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    let shared = Arc::new(store);

    // Seed two durable registrations (`/run-a`, `/run-b`).
    let reg_a_v1 = sample_registration("run-a", "proj-a", temp.path(), true, None, None);
    let mut reg_a_v2 = reg_a_v1.clone();
    reg_a_v2.request_identity = "req-run-a-v2".to_owned();
    let reg_b_v1 = sample_registration("run-b", "proj-a", temp.path(), true, None, None);
    let mut reg_b_v2 = reg_b_v1.clone();
    reg_b_v2.request_identity = "req-run-b-v2".to_owned();
    let reg_c = sample_registration("run-c", "proj-a", temp.path(), true, None, None);

    {
        let mut guard = shared.lock_inner();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-a".to_owned(),
                serde_json::to_string(&reg_a_v1).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-b".to_owned(),
                serde_json::to_string(&reg_b_v1).unwrap(),
                false,
                [],
            )
            .unwrap();
    }
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();

    // 1. In-memory-only REPLACE after dirty overlay capture and SQLite snapshot
    //    open, right BEFORE the first emitted row (disk source): must retry
    //    without calling visitor on obsolete v1 rows.
    shared.lock_inner().reset_operation_counts();
    {
        let hook_store = Arc::clone(&shared);
        let reg_a_v2_json = serde_json::to_string(&reg_a_v2).unwrap();
        shared.set_off_lock_hook(Some(Arc::new(move |phase, attempt| {
            if phase == ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish
                && attempt == 0
            {
                hook_store
                    .lock_inner()
                    .stage_upsert(
                        ColdHistoryField::TestRunRegistrations,
                        "/run-a".to_owned(),
                        reg_a_v2_json.clone(),
                        true,
                        [],
                    )
                    .unwrap();
            }
        })));
    }
    let mut seen_after_replace = Vec::new();
    shared
        .stream_complete_field(ColdHistoryField::TestRunRegistrations, |k, v| {
            let row: TestRunRegistration = serde_json::from_str(v)?;
            seen_after_replace.push((k.to_owned(), row.request_identity));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    shared.set_off_lock_hook(None);
    assert_eq!(
        seen_after_replace,
        vec![
            ("/run-a".to_owned(), "req-run-a-v2".to_owned()),
            ("/run-b".to_owned(), "req-run-b".to_owned()),
        ],
        "pre-emission resident replace must retry cleanly before invoking visitor"
    );
    assert_eq!(shared.lock_inner().operation_counts().stale_read_retries, 1);

    // 2. In-memory-only DELETE before first emission when the first candidate
    //    comes from the hot dirty overlay (`/run-a` is dirty): visitor must
    //    NEVER receive `/run-a` and sees only `/run-b` in one clean pass.
    shared.lock_inner().reset_operation_counts();
    {
        let hook_store = Arc::clone(&shared);
        shared.set_off_lock_hook(Some(Arc::new(move |phase, attempt| {
            if phase == ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish
                && attempt == 0
            {
                hook_store
                    .lock_inner()
                    .stage_logical_delete(ColdHistoryField::TestRunRegistrations, "/run-a", true)
                    .unwrap();
            }
        })));
    }
    let mut seen_after_delete = Vec::new();
    shared
        .stream_complete_field(ColdHistoryField::TestRunRegistrations, |k, v| {
            let row: TestRunRegistration = serde_json::from_str(v)?;
            seen_after_delete.push((k.to_owned(), row.request_identity));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    shared.set_off_lock_hook(None);
    assert_eq!(
        seen_after_delete,
        vec![("/run-b".to_owned(), "req-run-b".to_owned())],
        "pre-emission resident delete of hot-first row must retry before invoking visitor"
    );
    assert_eq!(shared.lock_inner().operation_counts().stale_read_retries, 1);

    // 3. Empty-result final validation retry: delete `/run-b` so attempt 0 sees
    //    an empty field, then insert `/run-c` in memory before final validation;
    //    stream must retry and emit `/run-c`.
    shared
        .lock_inner()
        .stage_logical_delete(ColdHistoryField::TestRunRegistrations, "/run-b", true)
        .unwrap();
    shared.lock_inner().reset_operation_counts();
    {
        let hook_store = Arc::clone(&shared);
        let reg_c_json = serde_json::to_string(&reg_c).unwrap();
        shared.set_off_lock_hook(Some(Arc::new(move |phase, attempt| {
            if phase == ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish
                && attempt == 0
            {
                hook_store
                    .lock_inner()
                    .stage_upsert(
                        ColdHistoryField::TestRunRegistrations,
                        "/run-c".to_owned(),
                        reg_c_json.clone(),
                        false,
                        [],
                    )
                    .unwrap();
            }
        })));
    }
    let mut seen_after_empty = Vec::new();
    shared
        .stream_complete_field(ColdHistoryField::TestRunRegistrations, |k, v| {
            let row: TestRunRegistration = serde_json::from_str(v)?;
            seen_after_empty.push((k.to_owned(), row.request_identity));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    shared.set_off_lock_hook(None);
    assert_eq!(
        seen_after_empty,
        vec![("/run-c".to_owned(), "req-run-c".to_owned())],
        "empty-result final validation must retry cleanly on concurrent resident insert"
    );
    assert_eq!(shared.lock_inner().operation_counts().stale_read_retries, 1);

    // 4. Mutation DURING emission (inside visitor after first row is emitted):
    //    proves lock is NOT held during visitor, MUST NOT retry or duplicate,
    //    and MUST return `StaleReadExhausted { attempts: 1 }` marking partial
    //    output invalid.
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    shared
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-b".to_owned(),
            serde_json::to_string(&reg_b_v1).unwrap(),
            false,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &shared, true, None).unwrap();
    shared.lock_inner().reset_operation_counts();

    let mut mid_stream_calls = Vec::new();
    let reg_b_v2_json = serde_json::to_string(&reg_b_v2).unwrap();
    let err = shared
        .stream_complete_field(ColdHistoryField::TestRunRegistrations, |k, v| {
            let row: TestRunRegistration = serde_json::from_str(v)?;
            mid_stream_calls.push((k.to_owned(), row.request_identity));
            if mid_stream_calls.len() == 1 {
                // Nonblocking try_lock directly inside visitor: fails fast with
                // an explicit assertion if a regression holds the resident
                // mutex across callbacks, and uses the obtained guard without
                // re-locking.
                let mut guard = shared.try_lock_inner().expect(
                    "resident mutex must not be held while invoking stream_complete_field visitor",
                );
                guard
                    .stage_upsert(
                        ColdHistoryField::TestRunRegistrations,
                        "/run-b".to_owned(),
                        reg_b_v2_json.clone(),
                        true,
                        [],
                    )
                    .unwrap();
            }
            Ok(ControlFlow::Continue(()))
        })
        .unwrap_err();
    assert!(
        matches!(err, ColdHistoryError::StaleReadExhausted { attempts: 1 }),
        "mutation during emission must reject partial output after 1 attempt without retry, got: {err:?}"
    );
    assert_eq!(
        mid_stream_calls,
        vec![
            ("/run-b".to_owned(), "req-run-b".to_owned()),
            ("/run-c".to_owned(), "req-run-c".to_owned()),
        ],
        "mid-stream mutation must not trigger retry or duplicate visitor calls"
    );
    assert_eq!(shared.lock_inner().operation_counts().stale_read_retries, 0);
}

#[test]
fn cold_history_restore_preserves_independent_hint_and_dependency_pins_across_rebuild_and_reopen() {
    let temp = TestTempRoot::create("cold-history-restore-independent-pins");
    let store_a = sample_store(temp.path(), "engram-a.db", "proj-a");

    // Build identical fixture rows ONCE so full rebuild and current-index
    // reopen operate on byte-identical durable units.
    // 1. Naming history:
    //    - ordinal 0: Prepared (inherently active) AND hinted in `unresolved_naming_works`
    //    - ordinal 1: Prepared (inherently active) WITHOUT external hint (control)
    let naming_hinted_prepared =
        sample_naming_history(&store_a, "work-hinted", "run-nh", "claim-nh", 1, false);
    let naming_hinted_published =
        sample_naming_history(&store_a, "work-hinted", "run-nh", "claim-nh", 1, true);
    let naming_solo_prepared =
        sample_naming_history(&store_a, "work-solo", "run-ns", "claim-ns", 1, false);
    let naming_solo_published =
        sample_naming_history(&store_a, "work-solo", "run-ns", "claim-ns", 1, true);

    // 2. Active registration + external `active_run_ids` hint + indirect
    //    dependency chain (`run-hinted` -> settled `obs-link` -> settled
    //    `cmp-indirect` on `run-indirect`), plus a solo active registration
    //    without any external hint or dependent row (control).
    let reg_hinted_active =
        sample_registration("run-hinted", "proj-a", temp.path(), false, None, None);
    let reg_hinted_settled =
        sample_registration("run-hinted", "proj-a", temp.path(), true, None, None);
    let reg_solo_active =
        sample_registration("run-solo-ctrl", "proj-a", temp.path(), false, None, None);
    let reg_solo_settled =
        sample_registration("run-solo-ctrl", "proj-a", temp.path(), true, None, None);
    let obs_link = sample_observation(
        temp.path(),
        "exec-link",
        "run-hinted",
        Some("run-indirect"),
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let obs_indirect_ref = sample_observation(
        temp.path(),
        "exec-indirect-base",
        "run-indirect",
        None,
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let cmp_indirect = sample_compacted("run-indirect", None, vec![], &obs_indirect_ref);

    // Verify BOTH restore paths identically under zero settled budget:
    // - pass 0 (`force_rebuild = true`): missing derived index -> full rebuild
    // - pass 1 (`force_rebuild = false`): already-Current index -> indexed reopen with 0 scan
    let mut rebuild_active_subset_snapshot = None;
    for force_rebuild in [true, false] {
        let db_path = temp.path().join(if force_rebuild {
            "state-rebuild.sqlite"
        } else {
            "state-reopen.sqlite"
        });
        let state_mutex = init_sqlite_state_and_mutex(&db_path);

        {
            let mut inner = state_mutex.lock().unwrap();
            inner
                .engram_work_naming_history
                .push(naming_hinted_prepared.clone());
            inner
                .engram_work_naming_history
                .push(naming_solo_prepared.clone());
            inner
                .test_run_registrations
                .insert("run-hinted".to_owned(), reg_hinted_active.clone());
            inner
                .test_run_registrations
                .insert("run-solo-ctrl".to_owned(), reg_solo_active.clone());
            inner
                .test_run_observations
                .insert("exec-link".to_owned(), obs_link.clone());
            inner
                .test_run_compacted
                .insert("run-indirect".to_owned(), cmp_indirect.clone());
        }
        let mut persist_cache = SqlitePersistConnectionCache::new();
        persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

        let mut pin_hints = ColdHistoryRebuildPinHints::default();
        pin_hints
            .unresolved_naming_works
            .insert((store_a.clone(), "work-hinted".to_owned()));
        pin_hints.active_run_ids.insert("run-hinted".to_owned());

        let zero_budget = ColdHistoryBudget::new(0, 0, 0);
        if !force_rebuild {
            // Prime a Current index first so the measured open takes the
            // zero-scan current-index reopen path.
            let (_, prime_report) = ColdHistorySharedStore::open_or_rebuild(
                db_path.clone(),
                zero_budget,
                &ColdHistoryRebuildPinHints::default(),
                2,
            )
            .unwrap();
            assert!(prime_report.rebuilt);
        }

        let (store, report) =
            ColdHistorySharedStore::open_or_rebuild(db_path.clone(), zero_budget, &pin_hints, 2)
                .unwrap();
        assert_eq!(report.rebuilt, force_rebuild);
        if !force_rebuild {
            assert_eq!(
                report.rows_streamed, 0,
                "current-index reopen must perform zero full-history scan"
            );
            assert_eq!(
                Some(&report.active_subset),
                rebuild_active_subset_snapshot.as_ref(),
                "current-index reopen must produce the exact same active_subset and restored_pins as full rebuild"
            );
        } else {
            rebuild_active_subset_snapshot = Some(report.active_subset.clone());
        }

        // Exact initial residency: 6 active entries (2 naming, 2 reg, 1 obs, 1 cmp),
        // zero settled, zero double counting, and solo controls carry no manual pins.
        {
            let guard = store.lock_inner();
            let counts = guard.residency_counts();
            assert_eq!(counts.dirty_entries, 0);
            assert_eq!(counts.settled_entries, 0);
            assert_eq!(counts.active_entries, 6);
            // Naming: only ordinal 0 (`work-hinted`) carries UnresolvedAuthority; ordinal 1 (`work-solo`) has 0 pins.
            assert_eq!(
                guard.owned_pin_count(ColdHistoryField::EngramWorkNamingHistory),
                1
            );
            // Registrations: only `/run-hinted` carries ActiveRun; `/run-solo-ctrl` has 0 pins.
            assert_eq!(
                guard.owned_pin_count(ColdHistoryField::TestRunRegistrations),
                1
            );
            // Observations: `/exec-link` carries ActiveRun + Dependency.
            assert_eq!(
                guard.owned_pin_count(ColdHistoryField::TestRunObservations),
                1
            );
            // Compacted: `/run-indirect` carries indirect Dependency pin.
            assert_eq!(guard.owned_pin_count(ColdHistoryField::TestRunCompacted), 1);
        }

        // A. No-hint controls: updating `work-solo` (ordinal 1) to Published and
        //    `run-solo-ctrl` to settled evicts BOTH immediately on commit with
        //    no manual unpin, while both remain readable in SQLite.
        {
            let mut guard = store.lock_inner();
            guard
                .stage_upsert(
                    ColdHistoryField::EngramWorkNamingHistory,
                    "/00000000000000000001".to_owned(),
                    serde_json::to_string(&naming_solo_published).unwrap(),
                    true,
                    [],
                )
                .unwrap();
            guard
                .stage_upsert(
                    ColdHistoryField::TestRunRegistrations,
                    "/run-solo-ctrl".to_owned(),
                    serde_json::to_string(&reg_solo_settled).unwrap(),
                    true,
                    [],
                )
                .unwrap();
        }
        commit_cold_history_capture(&db_path, &store, true, None).unwrap();
        {
            let guard = store.lock_inner();
            assert_eq!(guard.residency_counts().active_entries, 4);
            assert_eq!(guard.residency_counts().settled_entries, 0);
            assert!(!guard.is_resident(
                ColdHistoryField::EngramWorkNamingHistory,
                "/00000000000000000001"
            ));
            assert!(!guard.is_resident(ColdHistoryField::TestRunRegistrations, "/run-solo-ctrl"));
        }
        assert!(
            store
                .get_by_physical_key(
                    ColdHistoryField::EngramWorkNamingHistory,
                    "/00000000000000000001"
                )
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_by_physical_key(ColdHistoryField::TestRunRegistrations, "/run-solo-ctrl")
                .unwrap()
                .is_some()
        );

        // B. Hinted naming row (`Prepared` + `unresolved_naming_works`): same-ordinal
        //    update to `Published` clears inherent activity ONLY; row MUST stay in
        //    RAM until `UnresolvedAuthority` is explicitly released.
        store
            .lock_inner()
            .stage_upsert(
                ColdHistoryField::EngramWorkNamingHistory,
                "/00000000000000000000".to_owned(),
                serde_json::to_string(&naming_hinted_published).unwrap(),
                true,
                [],
            )
            .unwrap();
        commit_cold_history_capture(&db_path, &store, true, None).unwrap();
        assert!(store.lock_inner().is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000"
        ));
        assert_eq!(store.lock_inner().residency_counts().active_entries, 4);
        // Wrong pin kind must NOT release `UnresolvedAuthority`.
        store.lock_inner().unpin_key(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000",
            ColdHistoryPinKind::ActiveRun,
        );
        assert!(store.lock_inner().is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000"
        ));
        // Releasing `UnresolvedAuthority` removes it from RAM while SQLite still returns Published row.
        store.lock_inner().unpin_key(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000",
            ColdHistoryPinKind::UnresolvedAuthority,
        );
        assert!(!store.lock_inner().is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000"
        ));
        assert_eq!(store.lock_inner().residency_counts().active_entries, 3);
        let published_from_sqlite = store
            .get_by_physical_key(
                ColdHistoryField::EngramWorkNamingHistory,
                "/00000000000000000000",
            )
            .unwrap()
            .expect("evicted Published naming row must remain readable from SQLite");
        assert!(!published_from_sqlite.inherently_active);
        let decoded_naming: EngramWorkNamingHistory =
            serde_json::from_str(&published_from_sqlite.value_json).unwrap();
        assert_eq!(decoded_naming.work_id, "work-hinted");

        // C. Active registration + `active_run_ids` hint + indirect dependency:
        //    updating `/run-hinted` to settled keeps it in RAM under `ActiveRun`
        //    until explicitly unpinned; `/exec-link` stays in RAM until BOTH
        //    `ActiveRun` and `Dependency` release; `/run-indirect` stays in RAM
        //    until `Dependency` releases.
        store
            .lock_inner()
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-hinted".to_owned(),
                serde_json::to_string(&reg_hinted_settled).unwrap(),
                true,
                [],
            )
            .unwrap();
        commit_cold_history_capture(&db_path, &store, true, None).unwrap();
        assert!(
            store
                .lock_inner()
                .is_resident(ColdHistoryField::TestRunRegistrations, "/run-hinted")
        );
        assert_eq!(store.lock_inner().residency_counts().active_entries, 3);
        store.lock_inner().unpin_key(
            ColdHistoryField::TestRunRegistrations,
            "/run-hinted",
            ColdHistoryPinKind::ActiveRun,
        );
        assert!(
            !store
                .lock_inner()
                .is_resident(ColdHistoryField::TestRunRegistrations, "/run-hinted")
        );
        assert_eq!(store.lock_inner().residency_counts().active_entries, 2);
        let settled_reg_from_sqlite = store
            .get_by_physical_key(ColdHistoryField::TestRunRegistrations, "/run-hinted")
            .unwrap()
            .expect("evicted settled registration must remain readable from SQLite");
        assert!(!settled_reg_from_sqlite.inherently_active);

        // `/exec-link` has both `ActiveRun` (direct hint) and `Dependency` (from active `/run-hinted`).
        store.lock_inner().unpin_key(
            ColdHistoryField::TestRunObservations,
            "/exec-link",
            ColdHistoryPinKind::ActiveRun,
        );
        assert!(
            store
                .lock_inner()
                .is_resident(ColdHistoryField::TestRunObservations, "/exec-link"),
            "distinct Dependency pin must hold /exec-link until released"
        );
        store.lock_inner().unpin_key(
            ColdHistoryField::TestRunObservations,
            "/exec-link",
            ColdHistoryPinKind::Dependency,
        );
        assert!(
            !store
                .lock_inner()
                .is_resident(ColdHistoryField::TestRunObservations, "/exec-link")
        );
        assert!(
            store
                .get_by_physical_key(ColdHistoryField::TestRunObservations, "/exec-link")
                .unwrap()
                .is_some()
        );

        // Indirect dependency `/run-indirect` stays in RAM until `Dependency` releases.
        assert!(
            store
                .lock_inner()
                .is_resident(ColdHistoryField::TestRunCompacted, "/run-indirect")
        );
        assert_eq!(store.lock_inner().residency_counts().active_entries, 1);
        store.lock_inner().unpin_key(
            ColdHistoryField::TestRunCompacted,
            "/run-indirect",
            ColdHistoryPinKind::Dependency,
        );
        let final_counts = store.lock_inner().residency_counts();
        assert_eq!(final_counts.active_entries, 0);
        assert_eq!(final_counts.active_bytes, 0);
        assert_eq!(final_counts.active_memberships, 0);
        assert_eq!(final_counts.settled_entries, 0);
        assert!(
            !store
                .lock_inner()
                .is_resident(ColdHistoryField::TestRunCompacted, "/run-indirect")
        );
        assert!(
            store
                .get_by_physical_key(ColdHistoryField::TestRunCompacted, "/run-indirect")
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn cold_history_settlement_notice_and_declared_verdict_pending_inherent_activity_and_v1_rebuild() {
    let temp = TestTempRoot::create("cold-history-pending-notice-and-verdict");
    let db_path = temp.path().join("termal.sqlite");
    let _state_mutex = init_sqlite_state_and_mutex(&db_path);
    let zero_budget = ColdHistoryBudget::new(0, 0, 0);

    // 1. Registration with native completion settled AND Settled verification
    //    receipt, NO plain writer, NO external pins, ONLY `settlement_notice_undelivered = true`.
    let mut reg_undelivered = sample_registration(
        "run-notice-pending",
        "proj-a",
        temp.path(),
        true,
        None,
        None,
    );
    reg_undelivered.verification_record = Some(TestRunVerificationAck::Settled {
        receipt: EngramVerificationRecordReceipt {
            operation: "record".to_owned(),
            producer: "termal".to_owned(),
            verifications: Vec::new(),
            run_outcome: EngramVerificationRecordRunOutcome::Passed,
        },
        body_digest: "digest-notice".to_owned(),
    });
    reg_undelivered.settlement_notice_undelivered = true;
    let mut reg_delivered = reg_undelivered.clone();
    reg_delivered.settlement_notice_undelivered = false;

    // 2. Observation with terminal state + `summary.interrupted = true` +
    //    `declared_verdict_pending = true` (independent of `observation_is_monitored`,
    //    which returns false when interrupted).
    let mut obs_pending_verdict = sample_observation(
        temp.path(),
        "exec-verdict-pending",
        "run-verdict-pending",
        None,
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    obs_pending_verdict.summary.interrupted = true;
    obs_pending_verdict.declared_verdict_pending = true;
    let mut obs_settled_verdict = obs_pending_verdict.clone();
    obs_settled_verdict.declared_verdict_pending = false;

    let (store, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        zero_budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    // Stage and commit BOTH rows under zero settled budget with NO explicit pins.
    {
        let mut guard = store.lock_inner();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-notice-pending".to_owned(),
                serde_json::to_string(&reg_undelivered).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunObservations,
                "/exec-verdict-pending".to_owned(),
                serde_json::to_string(&obs_pending_verdict).unwrap(),
                false,
                [],
            )
            .unwrap();
    }
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();

    // Both must remain active after commit with zero fabricated manual pins.
    {
        let guard = store.lock_inner();
        let counts = guard.residency_counts();
        assert_eq!(counts.active_entries, 2);
        assert_eq!(counts.settled_entries, 0);
        assert_eq!(
            guard.owned_pin_count(ColdHistoryField::TestRunRegistrations),
            0
        );
        assert_eq!(
            guard.owned_pin_count(ColdHistoryField::TestRunObservations),
            0
        );
        assert!(guard.is_resident(
            ColdHistoryField::TestRunRegistrations,
            "/run-notice-pending"
        ));
        assert!(guard.is_resident(
            ColdHistoryField::TestRunObservations,
            "/exec-verdict-pending"
        ));
    }

    // An older v1 persisted index marker (from before these flags were
    // classified) MUST be rejected as IncompatibleVersion rather than treated
    // as Current, triggering a clean rebuild to the current version.
    {
        let conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        conn.execute(
            "UPDATE meta SET value = '1' WHERE key = ?1",
            rusqlite::params![COLD_HISTORY_INDEX_VERSION_KEY],
        )
        .unwrap();
        assert_eq!(
            cold_history_index_status(&conn).unwrap(),
            ColdHistoryIndexStatus::NeedsRebuild {
                reason: ColdHistoryRebuildReason::IncompatibleVersion
            }
        );
    }

    // Rebuild path retains both rows as inherently active with zero manual pins.
    let (rebuilt_store, rebuild_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        zero_budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(rebuild_report.rebuilt);
    assert_eq!(
        rebuilt_store.lock_inner().residency_counts().active_entries,
        2
    );
    assert_eq!(
        rebuilt_store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunRegistrations),
        0
    );
    assert_eq!(
        rebuilt_store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunObservations),
        0
    );

    // Current-index reopen path (0 rows streamed) produces identical subset.
    let (reopened_store, reopen_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        zero_budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!reopen_report.rebuilt);
    assert_eq!(reopen_report.rows_streamed, 0);
    assert_eq!(reopen_report.active_subset, rebuild_report.active_subset);

    // Clearing `settlement_notice_undelivered` while an independent `Wait` pin
    // exists MUST keep the Wait pin intact until explicitly unpinned; then the
    // registration evicts from RAM while remaining readable in SQLite.
    reopened_store.lock_inner().pin_key(
        ColdHistoryField::TestRunRegistrations,
        "/run-notice-pending",
        ColdHistoryPinKind::Wait,
    );
    reopened_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunRegistrations,
            "/run-notice-pending".to_owned(),
            serde_json::to_string(&reg_delivered).unwrap(),
            true,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &reopened_store, true, None).unwrap();
    assert!(reopened_store.lock_inner().is_resident(
        ColdHistoryField::TestRunRegistrations,
        "/run-notice-pending"
    ));
    assert_eq!(
        reopened_store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::TestRunRegistrations),
        1,
        "clearing inherent flag must preserve independent Wait pin"
    );
    reopened_store.lock_inner().unpin_key(
        ColdHistoryField::TestRunRegistrations,
        "/run-notice-pending",
        ColdHistoryPinKind::Wait,
    );
    assert!(!reopened_store.lock_inner().is_resident(
        ColdHistoryField::TestRunRegistrations,
        "/run-notice-pending"
    ));
    let reg_from_sqlite = reopened_store
        .get_by_physical_key(
            ColdHistoryField::TestRunRegistrations,
            "/run-notice-pending",
        )
        .unwrap()
        .expect("evicted delivered registration must remain readable in SQLite");
    assert!(!reg_from_sqlite.inherently_active);
    let decoded_reg: TestRunRegistration =
        serde_json::from_str(&reg_from_sqlite.value_json).unwrap();
    assert!(!decoded_reg.settlement_notice_undelivered);

    // Clearing `declared_verdict_pending` on the interrupted observation (no
    // independent pins) immediately evicts it on commit while SQLite retains it.
    reopened_store
        .lock_inner()
        .stage_upsert(
            ColdHistoryField::TestRunObservations,
            "/exec-verdict-pending".to_owned(),
            serde_json::to_string(&obs_settled_verdict).unwrap(),
            true,
            [],
        )
        .unwrap();
    commit_cold_history_capture(&db_path, &reopened_store, true, None).unwrap();
    {
        let guard = reopened_store.lock_inner();
        assert_eq!(guard.residency_counts().active_entries, 0);
        assert_eq!(guard.residency_counts().settled_entries, 0);
        assert!(!guard.is_resident(
            ColdHistoryField::TestRunObservations,
            "/exec-verdict-pending"
        ));
    }
    let obs_from_sqlite = reopened_store
        .get_by_physical_key(
            ColdHistoryField::TestRunObservations,
            "/exec-verdict-pending",
        )
        .unwrap()
        .expect("evicted settled observation must remain readable in SQLite");
    assert!(!obs_from_sqlite.inherently_active);
    let decoded_obs: TestRunCommandObservation =
        serde_json::from_str(&obs_from_sqlite.value_json).unwrap();
    assert!(!decoded_obs.declared_verdict_pending);
    assert!(decoded_obs.summary.interrupted);
}

#[test]
fn cold_history_component_closure_linear_traversals_multi_hint_proof_and_rebuild_reopen_parity() {
    let temp = TestTempRoot::create("cold-history-linear-component-closure");
    let store_a = sample_store(temp.path(), "engram-a.db", "proj-a");

    // Shared compacted proof referencing 3 distinct runs (`r1`, `r2`, `r3`):
    let obs_r1 = sample_observation(
        temp.path(),
        "exec-emb-r1",
        "r1",
        None,
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let obs_r2 = sample_observation(
        temp.path(),
        "exec-emb-r2",
        "r2",
        None,
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let obs_r3 = sample_observation(
        temp.path(),
        "exec-emb-r3",
        "r3",
        None,
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let cmp_shared = sample_compacted("r1", None, vec![obs_r2, obs_r3], &obs_r1);

    // Bridge observation linking `r3` -> `r4` + settled reg on `r4`, plus an
    // observation referencing `r1` in BOTH summary and artifact (must count `r1`
    // once for `direct_hint_count` and once for edge traversal).
    let obs_bridge = sample_observation(
        temp.path(),
        "exec-bridge",
        "r3",
        Some("r4"),
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let obs_dup_r1 = sample_observation(
        temp.path(),
        "exec-dup-r1",
        "r1",
        Some("r1"),
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );
    let reg_r4 = sample_registration("r4", "proj-a", temp.path(), true, None, None);

    // Separate component: solo inherently active registration (must NOT self-pin).
    let reg_solo = sample_registration("r-solo", "proj-a", temp.path(), false, None, None);
    // Unreachable settled registration (must NOT be visited or fetched).
    let reg_cold = sample_registration("r-cold", "proj-a", temp.path(), true, None, None);
    // Non-graph pin: Prepared naming row hinted in `unresolved_naming_works`.
    let naming_hinted =
        sample_naming_history(&store_a, "work-nongraph", "run-ng", "claim-ng", 1, false);

    let db_rebuild = temp.path().join("rebuild.sqlite");
    let db_reopen = temp.path().join("reopen.sqlite");
    for db_path in [&db_rebuild, &db_reopen] {
        let state_mutex = init_sqlite_state_and_mutex(db_path);
        {
            let mut inner = state_mutex.lock().unwrap();
            inner
                .test_run_compacted
                .insert("cmp-shared".to_owned(), cmp_shared.clone());
            inner
                .test_run_observations
                .insert("exec-bridge".to_owned(), obs_bridge.clone());
            inner
                .test_run_observations
                .insert("exec-dup-r1".to_owned(), obs_dup_r1.clone());
            inner
                .test_run_registrations
                .insert("r4".to_owned(), reg_r4.clone());
            inner
                .test_run_registrations
                .insert("r-solo".to_owned(), reg_solo.clone());
            inner
                .test_run_registrations
                .insert("r-cold".to_owned(), reg_cold.clone());
            inner.engram_work_naming_history.push(naming_hinted.clone());
        }
        let mut persist_cache = SqlitePersistConnectionCache::new();
        persist_state_mutex_delta(&mut persist_cache, db_path, &state_mutex);
    }

    // Prime Current index on `db_reopen`.
    let (_, prime_report) = ColdHistorySharedStore::open_or_rebuild(
        db_reopen.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(prime_report.rebuilt);

    // Case 1: All 4 runs hinted (`r1`, `r2`, `r3`, `r4`) + non-graph naming hint.
    let mut hints_all4 = ColdHistoryRebuildPinHints::default();
    for r in ["r1", "r2", "r3", "r4"] {
        hints_all4.active_run_ids.insert(r.to_owned());
    }
    hints_all4
        .unresolved_naming_works
        .insert((store_a.clone(), "work-nongraph".to_owned()));

    reset_test_cold_history_sqlite_stats();
    let (_, rebuild_report_4) = ColdHistorySharedStore::open_or_rebuild(
        db_rebuild.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &hints_all4,
        2,
    )
    .unwrap();
    let rebuild_stats_4 = test_cold_history_sqlite_stats();

    reset_test_cold_history_sqlite_stats();
    let (reopen_store_4, reopen_report_4) = ColdHistorySharedStore::open_or_rebuild(
        db_reopen.clone(),
        ColdHistoryBudget::new(0, 0, 0),
        &hints_all4,
        2,
    )
    .unwrap();
    let reopen_stats_4 = test_cold_history_sqlite_stats();

    assert!(rebuild_report_4.rebuilt);
    assert!(!reopen_report_4.rebuilt);
    assert_eq!(reopen_report_4.rows_streamed, 0);
    assert_eq!(
        rebuild_report_4.active_subset,
        reopen_report_4.active_subset
    );

    // Exact linear traversal counts on BOTH rebuild and current-index reopen:
    // - 5 distinct reachable runs (`r1`, `r2`, `r3`, `r4`, `r-solo`), never `r-cold`
    // - 5 distinct reachable run-graph units (`cmp-shared`, `exec-bridge`, `exec-dup-r1`, `r4`, `r-solo`)
    // - 8 unique bipartite incidences:
    //   r1 -> {cmp-shared, exec-dup-r1} (2)
    //   r2 -> {cmp-shared} (1)
    //   r3 -> {cmp-shared, exec-bridge} (2)
    //   r4 -> {exec-bridge, r4} (2)
    //   r-solo -> {r-solo} (1)
    for stats in [rebuild_stats_4, reopen_stats_4] {
        assert_eq!(stats.closure_run_visits, 5);
        assert_eq!(stats.closure_unit_visits, 5);
        assert_eq!(stats.closure_edge_traversals, 8);
    }

    // Verify exact restored pin reasons:
    let cmp_pins_4 =
        rebuild_report_4.active_subset[&ColdHistoryField::TestRunCompacted]["/cmp-shared"]
            .restored_pins;
    assert!(cmp_pins_4.active_run_hint);
    assert!(
        cmp_pins_4.dependency,
        "cmp-shared matches 3 of 4 hinted runs in component -> indirect dependency on r4"
    );
    let dup_pins_4 =
        rebuild_report_4.active_subset[&ColdHistoryField::TestRunObservations]["/exec-dup-r1"]
            .restored_pins;
    assert!(dup_pins_4.active_run_hint);
    assert!(dup_pins_4.dependency);
    let solo_pins_4 =
        rebuild_report_4.active_subset[&ColdHistoryField::TestRunRegistrations]["/r-solo"]
            .restored_pins;
    assert!(
        !solo_pins_4.active_run_hint && !solo_pins_4.dependency,
        "solo inherently active unit must not self-pin"
    );
    let naming_pins_4 = rebuild_report_4.active_subset[&ColdHistoryField::EngramWorkNamingHistory]
        ["/00000000000000000000"]
        .restored_pins;
    assert!(naming_pins_4.unresolved_authority_hint);
    assert!(!naming_pins_4.active_run_hint && !naming_pins_4.dependency);
    assert!(
        !rebuild_report_4.active_subset[&ColdHistoryField::TestRunRegistrations]
            .contains_key("/r-cold"),
        "unreachable settled unit must not be restored"
    );
    assert!(
        !reopen_store_4
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunRegistrations, "/r-cold")
    );

    // Case 2: Only `r1`, `r2`, `r3` hinted (`r4` NOT hinted):
    // - `cmp-shared` directly matches ALL 3 hinted runs in its component ->
    //   `active_run_hint = true`, `dependency = false` (no indirect hint or other inherent unit!)
    // - `exec-bridge` directly matches 1 of 3 (`r3`) -> `active_run_hint = true`, `dependency = true`
    // - `r4` directly matches 0 of 3 -> `active_run_hint = false`, `dependency = true` (purely indirect)
    let mut hints_3 = ColdHistoryRebuildPinHints::default();
    for r in ["r1", "r2", "r3"] {
        hints_3.active_run_ids.insert(r.to_owned());
    }
    reset_test_cold_history_sqlite_stats();
    let (_, reopen_report_3) = ColdHistorySharedStore::open_or_rebuild(
        db_reopen,
        ColdHistoryBudget::new(0, 0, 0),
        &hints_3,
        2,
    )
    .unwrap();
    let reopen_stats_3 = test_cold_history_sqlite_stats();
    assert_eq!(reopen_stats_3.closure_run_visits, 5);
    assert_eq!(reopen_stats_3.closure_unit_visits, 5);
    assert_eq!(reopen_stats_3.closure_edge_traversals, 8);

    let cmp_pins_3 =
        reopen_report_3.active_subset[&ColdHistoryField::TestRunCompacted]["/cmp-shared"]
            .restored_pins;
    assert!(cmp_pins_3.active_run_hint);
    assert!(
        !cmp_pins_3.dependency,
        "when every hinted run in component directly matches cmp-shared, dependency must be false"
    );
    let bridge_pins_3 =
        reopen_report_3.active_subset[&ColdHistoryField::TestRunObservations]["/exec-bridge"]
            .restored_pins;
    assert!(bridge_pins_3.active_run_hint && bridge_pins_3.dependency);
    let r4_pins_3 =
        reopen_report_3.active_subset[&ColdHistoryField::TestRunRegistrations]["/r4"].restored_pins;
    assert!(!r4_pins_3.active_run_hint && r4_pins_3.dependency);
}

#[test]
fn cold_history_store_path_component_encoding_parity_and_v2_to_v3_rebuild() {
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf, Prefix};

    // 1. Canonical path component key matches `Path::eq` in both directions:
    //    equivalent lexical spellings encode identically; non-equivalent paths
    //    (including `..`, case differences, leading `.`, Unix backslashes, and
    //    segment boundary splits) stay distinct.
    let equivalent_pairs = [
        ("/srv/engram/./store.sqlite", "/srv/engram/store.sqlite"),
        ("/srv/engram//store.sqlite", "/srv/engram/store.sqlite"),
        (
            "/srv/engram/sub/./store.sqlite",
            "/srv/engram/sub/store.sqlite",
        ),
    ];
    for (lhs, rhs) in equivalent_pairs {
        assert_eq!(Path::new(lhs), Path::new(rhs));
        assert_eq!(
            serde_json::to_string(&encode_path_components_key(Path::new(lhs))).unwrap(),
            serde_json::to_string(&encode_path_components_key(Path::new(rhs))).unwrap(),
            "equivalent Path spellings must encode identically: {lhs} vs {rhs}"
        );
    }
    let distinct_pairs = [
        ("/srv/engram/../store.sqlite", "/srv/store.sqlite"),
        ("/srv/engram/Store.sqlite", "/srv/engram/store.sqlite"),
        ("./store.sqlite", "store.sqlite"),
        ("/srv/engram/a/bc", "/srv/engram/ab/c"),
        #[cfg(unix)]
        (r"/srv/engram\store.sqlite", "/srv/engram/store.sqlite"),
    ];
    for (lhs, rhs) in distinct_pairs {
        assert_ne!(Path::new(lhs), Path::new(rhs));
        assert_ne!(
            serde_json::to_string(&encode_path_components_key(Path::new(lhs))).unwrap(),
            serde_json::to_string(&encode_path_components_key(Path::new(rhs))).unwrap(),
            "non-equivalent Path spellings must stay distinct: {lhs} vs {rhs}"
        );
    }

    // Parsed Windows `Prefix::kind()` variants & field boundaries encode
    // unambiguously without raw-spelling drift.
    assert_eq!(
        encode_path_prefix_kind(Prefix::Disk(b'C')),
        encode_path_prefix_kind(Prefix::Disk(b'C'))
    );
    assert_ne!(
        encode_path_prefix_kind(Prefix::Disk(b'C')),
        encode_path_prefix_kind(Prefix::Disk(b'D'))
    );
    assert_ne!(
        encode_path_prefix_kind(Prefix::Disk(b'C')),
        encode_path_prefix_kind(Prefix::VerbatimDisk(b'C'))
    );
    assert_ne!(
        encode_path_prefix_kind(Prefix::UNC(OsStr::new("a"), OsStr::new("bc"))),
        encode_path_prefix_kind(Prefix::UNC(OsStr::new("ab"), OsStr::new("c")))
    );
    assert_ne!(
        encode_path_prefix_kind(Prefix::UNC(OsStr::new("srv"), OsStr::new("sh"))),
        encode_path_prefix_kind(Prefix::VerbatimUNC(OsStr::new("srv"), OsStr::new("sh")))
    );
    assert_ne!(
        encode_path_prefix_kind(Prefix::Verbatim(OsStr::new("dev"))),
        encode_path_prefix_kind(Prefix::DeviceNS(OsStr::new("dev")))
    );
    #[cfg(windows)]
    {
        assert_eq!(
            Path::new(r"c:\srv\.\store.sqlite"),
            Path::new(r"C:\srv\store.sqlite")
        );
        assert_eq!(
            encode_path_components_key(Path::new(r"c:\srv\.\store.sqlite")),
            encode_path_components_key(Path::new(r"C:\srv\store.sqlite"))
        );
    }

    // 2. End-to-end rebuild vs zero-scan Current-index reopen & lifecycle
    //    lookup parity across equivalent `EngramAuthorityStoreKey` spellings.
    let temp = TestTempRoot::create("cold-history-path-component-parity");
    let db_path = temp.path().join("termal.sqlite");
    let state_mutex = init_sqlite_state_and_mutex(&db_path);

    let store_dot = EngramAuthorityStoreKey {
        database_path: PathBuf::from("/srv/engram/./store.sqlite"),
        project_id: "proj-path".to_owned(),
    };
    let store_clean = EngramAuthorityStoreKey {
        database_path: PathBuf::from("/srv/engram/store.sqlite"),
        project_id: "proj-path".to_owned(),
    };
    let store_slash = EngramAuthorityStoreKey {
        database_path: PathBuf::from("/srv/engram//store.sqlite"),
        project_id: "proj-path".to_owned(),
    };
    let store_different = EngramAuthorityStoreKey {
        database_path: PathBuf::from("/srv/engram/../store.sqlite"),
        project_id: "proj-path".to_owned(),
    };
    assert_eq!(store_dot, store_clean);
    assert_eq!(store_dot, store_slash);
    assert_ne!(store_dot, store_different);

    let naming_published =
        sample_naming_history(&store_dot, "work-path", "run-np", "claim-np", 1, true);
    let binding = sample_binding("work-path", "run-lc", "claim-lc");
    let assoc =
        sample_evidence_association(&store_dot, "work-path", "run-lc", "claim-lc", "prod-lc");
    let obs_lc = sample_observation(
        temp.path(),
        "exec-lc",
        "run-lc",
        None,
        Some("proj-path"),
        Some("s1"),
        None,
        None,
        "tool-lc",
        true,
        vec![assoc],
    );
    let cmp_lc = sample_compacted("run-lc-cmp", None, vec![obs_lc.clone()], &obs_lc);

    {
        let mut inner = state_mutex.lock().unwrap();
        inner.engram_work_naming_history.push(naming_published);
        inner
            .test_run_observations
            .insert("exec-lc".to_owned(), obs_lc);
        inner
            .test_run_compacted
            .insert("run-lc-cmp".to_owned(), cmp_lc);
    }
    let mut persist_cache = SqlitePersistConnectionCache::new();
    persist_state_mutex_delta(&mut persist_cache, &db_path, &state_mutex);

    let mut hints_clean = ColdHistoryRebuildPinHints::default();
    hints_clean
        .unresolved_naming_works
        .insert((store_clean.clone(), "work-path".to_owned()));
    let mut hints_slash = ColdHistoryRebuildPinHints::default();
    hints_slash
        .unresolved_naming_works
        .insert((store_slash.clone(), "work-path".to_owned()));

    let zero_budget = ColdHistoryBudget::new(0, 0, 0);
    let (rebuilt_store, rebuild_report) =
        ColdHistorySharedStore::open_or_rebuild(db_path.clone(), zero_budget, &hints_clean, 2)
            .unwrap();
    assert!(rebuild_report.rebuilt);
    assert_eq!(
        rebuilt_store.lock_inner().residency_counts().active_entries,
        1
    );
    assert_eq!(
        rebuilt_store
            .lock_inner()
            .owned_pin_count(ColdHistoryField::EngramWorkNamingHistory),
        1
    );

    // Zero-scan Current-index reopen with BOTH clean and double-slash spellings
    // must restore the identical naming row and `UnresolvedAuthority` pin.
    for hints in [&hints_clean, &hints_slash] {
        let (reopened_store, reopen_report) =
            ColdHistorySharedStore::open_or_rebuild(db_path.clone(), zero_budget, hints, 2)
                .unwrap();
        assert!(!reopen_report.rebuilt);
        assert_eq!(reopen_report.rows_streamed, 0);
        assert_eq!(
            reopen_report.active_subset, rebuild_report.active_subset,
            "current-index reopen must match rebuild on equivalent store path spellings"
        );
        assert!(reopened_store.lock_inner().is_resident(
            ColdHistoryField::EngramWorkNamingHistory,
            "/00000000000000000000"
        ));
    }

    // Lifecycle queries with equivalent clean/slash paths hit both observation
    // and compacted rows, while non-equivalent `..` path misses.
    let lc_clean = TestRunLifecycleKey::new(
        &store_clean,
        &binding.root_execution_id,
        &binding.work_id,
        &binding.run_id,
        &binding.claim_id,
    );
    let lc_slash = TestRunLifecycleKey::new(
        &store_slash,
        &binding.root_execution_id,
        &binding.work_id,
        &binding.run_id,
        &binding.claim_id,
    );
    let lc_diff = TestRunLifecycleKey::new(
        &store_different,
        &binding.root_execution_id,
        &binding.work_id,
        &binding.run_id,
        &binding.claim_id,
    );
    let obs_hits = rebuilt_store
        .query(&ColdHistoryQuery::ObsLifecycle(&lc_clean))
        .unwrap();
    assert_eq!(obs_hits.len(), 1);
    assert_eq!(obs_hits[0].item_key, "/exec-lc");
    let cmp_hits = rebuilt_store
        .query(&ColdHistoryQuery::CmpLifecycle(&lc_slash))
        .unwrap();
    assert_eq!(cmp_hits.len(), 1);
    assert_eq!(cmp_hits[0].item_key, "/run-lc-cmp");
    assert!(
        rebuilt_store
            .query(&ColdHistoryQuery::ObsLifecycle(&lc_diff))
            .unwrap()
            .is_empty()
    );
    assert!(
        rebuilt_store
            .query(&ColdHistoryQuery::CmpLifecycle(&lc_diff))
            .unwrap()
            .is_empty()
    );

    // 3. Index version gate: a persisted v2 marker is rejected as
    //    IncompatibleVersion before use, explicit rebuild upgrades to v3, and
    //    subsequent reopen sees Current with zero history scan.
    {
        let conn = open_sqlite_state_connection_unconfigured(&db_path).unwrap();
        conn.execute(
            "UPDATE meta SET value = '2' WHERE key = ?1",
            rusqlite::params![COLD_HISTORY_INDEX_VERSION_KEY],
        )
        .unwrap();
        assert_eq!(
            cold_history_index_status(&conn).unwrap(),
            ColdHistoryIndexStatus::NeedsRebuild {
                reason: ColdHistoryRebuildReason::IncompatibleVersion
            }
        );
    }
    let (_, v3_rebuild) =
        ColdHistorySharedStore::open_or_rebuild(db_path.clone(), zero_budget, &hints_clean, 2)
            .unwrap();
    assert!(v3_rebuild.rebuilt);
    {
        let conn = open_sqlite_state_read_connection(&db_path).unwrap();
        assert!(matches!(
            cold_history_index_status(&conn).unwrap(),
            ColdHistoryIndexStatus::Current { .. }
        ));
    }
    let (_, v3_reopen) =
        ColdHistorySharedStore::open_or_rebuild(db_path, zero_budget, &hints_clean, 2).unwrap();
    assert!(!v3_reopen.rebuilt);
    assert_eq!(v3_reopen.rows_streamed, 0);
    assert_eq!(v3_reopen.active_subset, v3_rebuild.active_subset);
}

#[test]
fn cold_history_compacted_frozen_notice_and_binding_retry_evict_while_live_registrations_stay_active()
 {
    let temp = TestTempRoot::create("cold-history-compacted-frozen-flags");
    let db_path = temp.path().join("termal.sqlite");
    let _state_mutex = init_sqlite_state_and_mutex(&db_path);
    let zero_budget = ColdHistoryBudget::new(0, 0, 0);
    let store_a = sample_store(temp.path(), "engram-a.db", "proj-a");

    let settled_obs = sample_observation(
        temp.path(),
        "exec-cmp-base",
        "run-cmp-base",
        None,
        Some("proj-a"),
        Some("s1"),
        None,
        None,
        "tool-a",
        true,
        vec![],
    );

    // 1. Compacted proof embedding a registration whose owner session is gone
    //    and whose `settlement_notice_undelivered` remained `true` at compaction.
    let mut reg_gone_owner =
        sample_registration("run-cmp-notice", "proj-a", temp.path(), true, None, None);
    reg_gone_owner.owning_session_id = "session-gone-owner".to_owned();
    reg_gone_owner.verification_record = Some(TestRunVerificationAck::Settled {
        receipt: EngramVerificationRecordReceipt {
            operation: "record".to_owned(),
            producer: "termal".to_owned(),
            verifications: Vec::new(),
            run_outcome: EngramVerificationRecordRunOutcome::Passed,
        },
        body_digest: "digest-gone-owner".to_owned(),
    });
    reg_gone_owner.settlement_notice_undelivered = true;
    let cmp_gone_notice = sample_compacted(
        "run-cmp-notice",
        Some(reg_gone_owner.clone()),
        vec![],
        &settled_obs,
    );

    // 2. Compacted proof embedding a bound registration whose initiating session
    //    is gone and whose `verification_record` remained `BindingRetry`.
    let make_named_root = || TestRunNamedRoot {
        workspace_id: "/repo/.tmp/wt-sample".to_owned(),
        generation: 1,
    };
    let mut reg_gone_init =
        sample_registration("run-cmp-retry", "proj-a", temp.path(), true, None, None);
    reg_gone_init.initiating_session_id = "session-gone-init".to_owned();
    reg_gone_init.work_binding = Some(sample_binding("w-retry", "run-cmp-retry", "c-retry"));
    reg_gone_init.named_root = Some(make_named_root());
    reg_gone_init.authority_store = Some(store_a.clone());
    reg_gone_init.verification_record = Some(TestRunVerificationAck::BindingRetry {
        wait: None,
        body_digest: "digest-gone-init".to_owned(),
    });
    let cmp_gone_retry = sample_compacted(
        "run-cmp-retry",
        Some(reg_gone_init.clone()),
        vec![],
        &settled_obs,
    );

    // 3. Controls that MUST remain inherently active:
    //    (a) live registration with `settlement_notice_undelivered = true`
    //    (b) live bound registration with `BindingRetry`
    //    (c) compacted proof embedding a bound registration with `Received`
    //    (d) compacted proof embedding a registration with `pending_plain_writer`
    let mut reg_live_notice = reg_gone_owner.clone();
    reg_live_notice.run_id = "run-live-notice".to_owned();
    let mut reg_live_retry = reg_gone_init.clone();
    reg_live_retry.run_id = "run-live-retry".to_owned();
    reg_live_retry.work_binding = Some(sample_binding("w-retry", "run-live-retry", "c-retry"));

    let mut reg_received =
        sample_registration("run-cmp-received", "proj-a", temp.path(), true, None, None);
    reg_received.work_binding = Some(sample_binding("w-recv", "run-cmp-received", "c-recv"));
    reg_received.named_root = Some(make_named_root());
    reg_received.authority_store = Some(store_a.clone());
    reg_received.verification_record = Some(TestRunVerificationAck::Received {
        receipt: EngramVerificationRecordReceipt {
            operation: "record".to_owned(),
            producer: "termal".to_owned(),
            verifications: Vec::new(),
            run_outcome: EngramVerificationRecordRunOutcome::Passed,
        },
        body_digest: "digest-recv".to_owned(),
    });
    let cmp_received =
        sample_compacted("run-cmp-received", Some(reg_received), vec![], &settled_obs);

    let reg_plain_writer = sample_registration(
        "run-cmp-plain",
        "proj-a",
        temp.path(),
        true,
        Some("/repo/.tmp/wt-plain"),
        None,
    );
    let cmp_plain_writer = sample_compacted(
        "run-cmp-plain",
        Some(reg_plain_writer),
        vec![],
        &settled_obs,
    );

    // Independent explicit pin control on a settled compacted proof with
    // `settlement_notice_undelivered = true`.
    let mut cmp_pinned_notice = cmp_gone_notice.clone();
    cmp_pinned_notice.summary.run_id = "run-cmp-pinned-notice".to_owned();

    let (store, _) = ColdHistorySharedStore::open_or_rebuild(
        db_path.clone(),
        zero_budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();

    {
        let mut guard = store.lock_inner();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunCompacted,
                "/run-cmp-notice".to_owned(),
                serde_json::to_string(&cmp_gone_notice).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunCompacted,
                "/run-cmp-retry".to_owned(),
                serde_json::to_string(&cmp_gone_retry).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunCompacted,
                "/run-cmp-pinned-notice".to_owned(),
                serde_json::to_string(&cmp_pinned_notice).unwrap(),
                false,
                [ColdHistoryPinKind::Wait],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-live-notice".to_owned(),
                serde_json::to_string(&reg_live_notice).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunRegistrations,
                "/run-live-retry".to_owned(),
                serde_json::to_string(&reg_live_retry).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunCompacted,
                "/run-cmp-received".to_owned(),
                serde_json::to_string(&cmp_received).unwrap(),
                false,
                [],
            )
            .unwrap();
        guard
            .stage_upsert(
                ColdHistoryField::TestRunCompacted,
                "/run-cmp-plain".to_owned(),
                serde_json::to_string(&cmp_plain_writer).unwrap(),
                false,
                [],
            )
            .unwrap();
    }
    commit_cold_history_capture(&db_path, &store, true, None).unwrap();

    // The two compacted proofs with frozen gone-owner notice / BindingRetry
    // MUST evict under budget 0, while the 4 active controls + 1 Wait-pinned
    // proof stay resident (5 active entries total).
    {
        let guard = store.lock_inner();
        assert_eq!(guard.residency_counts().active_entries, 5);
        assert_eq!(guard.residency_counts().settled_entries, 0);
        assert!(!guard.is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-notice"));
        assert!(!guard.is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-retry"));
        assert!(guard.is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-pinned-notice"));
        assert!(guard.is_resident(ColdHistoryField::TestRunRegistrations, "/run-live-notice"));
        assert!(guard.is_resident(ColdHistoryField::TestRunRegistrations, "/run-live-retry"));
        assert!(guard.is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-received"));
        assert!(guard.is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-plain"));
    }

    // Releasing the independent Wait pin on `/run-cmp-pinned-notice` evicts it.
    store.lock_inner().unpin_key(
        ColdHistoryField::TestRunCompacted,
        "/run-cmp-pinned-notice",
        ColdHistoryPinKind::Wait,
    );
    assert!(
        !store
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-pinned-notice")
    );
    assert_eq!(store.lock_inner().residency_counts().active_entries, 4);

    // Reopen under zero settled budget: only the 4 truly active controls are
    // restored, while the evicted compacted proofs remain intact in SQLite
    // with their exact historical embedded flags preserved.
    let (reopened, reopen_report) = ColdHistorySharedStore::open_or_rebuild(
        db_path,
        zero_budget,
        &ColdHistoryRebuildPinHints::default(),
        2,
    )
    .unwrap();
    assert!(!reopen_report.rebuilt);
    assert_eq!(reopen_report.rows_streamed, 0);
    assert_eq!(reopened.lock_inner().residency_counts().active_entries, 4);
    assert!(
        !reopened
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-notice")
    );
    assert!(
        !reopened
            .lock_inner()
            .is_resident(ColdHistoryField::TestRunCompacted, "/run-cmp-retry")
    );

    let read_notice = reopened
        .get_by_physical_key(ColdHistoryField::TestRunCompacted, "/run-cmp-notice")
        .unwrap()
        .expect("evicted compacted proof with frozen notice must stay readable in SQLite");
    assert!(!read_notice.inherently_active);
    let decoded_notice: TestRunCompacted = serde_json::from_str(&read_notice.value_json).unwrap();
    assert!(
        decoded_notice
            .registration
            .as_ref()
            .is_some_and(|reg| reg.settlement_notice_undelivered)
    );

    let read_retry = reopened
        .get_by_physical_key(ColdHistoryField::TestRunCompacted, "/run-cmp-retry")
        .unwrap()
        .expect("evicted compacted proof with frozen BindingRetry must stay readable in SQLite");
    assert!(!read_retry.inherently_active);
    let decoded_retry: TestRunCompacted = serde_json::from_str(&read_retry.value_json).unwrap();
    assert!(matches!(
        decoded_retry
            .registration
            .as_ref()
            .and_then(|reg| reg.verification_record.as_ref()),
        Some(TestRunVerificationAck::BindingRetry { body_digest, .. })
            if body_digest == "digest-gone-init"
    ));
}
