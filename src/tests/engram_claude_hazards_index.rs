// Deterministic unit tests for `EngramHazardIndexCache` and bounded Claude
// interference / concurrent-writer checks under `StateMutex<StateInner>`.
//
// Owns: operation-count proof that ACP tool-call completion and repeated
// hazard/overlap checks avoid full session and delegation scans, exact parity
// against uncached reference scans across own-session, cross-session,
// read-only delegation child, and deleted-session hazards, and cache
// invalidation on same-length delegation mutations and structural session edits.
use super::*;

fn writable_policy() -> DelegationWritePolicy {
    DelegationWritePolicy::SharedWorktree {
        owned_paths: Vec::new(),
    }
}

fn sample_delegation(
    id: &str,
    parent_session_id: &str,
    child_session_id: &str,
    write_policy: DelegationWritePolicy,
) -> DelegationRecord {
    DelegationRecord {
        project_basis_recorded: true,
        original_project_id: None,
        id: id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        child_session_id: child_session_id.to_owned(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Completed,
        title: format!("Delegation {id}"),
        prompt: "Review.".to_owned(),
        cwd: "/repo/a".to_owned(),
        agent: Agent::Claude,
        model: None,
        write_policy,
        base_revision: None,
        created_at: "2026-12-14T00:00:00Z".to_owned(),
        started_at: None,
        completed_at: None,
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: 0,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    }
}

fn open_turn_check(key: &str, command_line: &str, root: &str) -> EngramTurnCheck {
    let root_path = PathBuf::from(root);
    EngramTurnCheck {
        host_turn_ref: "turn-1".to_owned(),
        key: key.to_owned(),
        sequence: 1,
        command: engram_check_command(command_line).expect("recognized check command"),
        declared: None,
        target: EngramCheckTarget {
            root: root_path.clone(),
            directory: root_path,
            common_dir_key: None,
        },
        toolchain: EngramCapture::settled(None),
        started_at: "2026-12-14T00:00:00Z".to_owned(),
        sandbox: None,
        start_basis: EngramCapture::settled(None),
        overlapped: false,
        overlap_cause: None,
        fenced_by_outstanding: None,
        runtime_output_cut: false,
        end: None,
        ended_at: None,
        keyed_by_line: false,
    }
}

fn claude_entry(
    token: &str,
    key: &str,
    turn_generation: u64,
    background: bool,
    self_gate: bool,
    locations: Vec<Option<String>>,
) -> ClaudeOutstandingEntry {
    ClaudeOutstandingEntry {
        token: RuntimeToken::Claude(token.to_owned()),
        key: key.to_owned(),
        origin: ClaudeWorkOrigin::Attempt { turn_generation },
        background,
        nested: false,
        self_gate,
        locations,
        registered_at: engram_interference_tick(),
    }
}

fn set_session_worktree(record: &mut SessionRecord, workdir: &str) -> String {
    let key = engram_path_key(FsPath::new(workdir));
    record.session.workdir = workdir.to_owned();
    record.engram.workdir_worktree = Some((
        workdir.to_owned(),
        EngramWriterWorkdir::Worktree(key.clone()),
    ));
    key
}

fn assert_hazards_parity(inner: &mut StateInner) {
    let expected = engram_claude_hazards_uncached(inner);
    let actual = engram_claude_hazards(inner);
    assert_eq!(actual, expected);
}

#[test]
fn reconcile_claude_consumer_short_circuits_without_reconcilable_state() {
    let mut inner = StateInner::new();
    let consumer = inner.create_session(
        Agent::Gemini,
        Some("ACP Consumer".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let claude = inner.create_session(
        Agent::Claude,
        Some("Claude Peer".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let _idle = inner.create_session(
        Agent::Codex,
        Some("Idle Peer".to_owned()),
        "/repo/b".to_owned(),
        None,
        None,
    );
    let consumer_idx = inner.find_session_index(&consumer.session.id).unwrap();
    let claude_idx = inner.find_session_index(&claude.session.id).unwrap();
    let root_a = set_session_worktree(&mut inner.sessions[claude_idx], "/repo/a");
    inner.sessions[claude_idx]
        .claude_outstanding
        .entries
        .push_back(claude_entry(
            "claude-rt-1",
            "bg-1",
            1,
            true,
            false,
            vec![Some(root_a)],
        ));
    inner.delegations.push(sample_delegation(
        "del-ro",
        &consumer.session.id,
        &claude.session.id,
        DelegationWritePolicy::ReadOnly,
    ));
    inner.delegations.push(sample_delegation(
        "del-rw",
        &consumer.session.id,
        "other-child",
        writable_policy(),
    ));

    let ((), counts) =
        observe_engram_hazard_scans(|| engram_reconcile_claude_consumer(&mut inner, consumer_idx));
    assert_eq!(counts.session_index_visits, 0);
    assert_eq!(counts.delegation_scans, 0);
    assert_eq!(counts.session_hazard_evals, 0);
}

#[test]
fn reconcile_claude_consumer_avoids_full_session_and_delegation_scans_in_steady_state() {
    let mut inner = StateInner::new();
    let consumer = inner.create_session(
        Agent::Gemini,
        Some("ACP Consumer".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let claude = inner.create_session(
        Agent::Claude,
        Some("Claude Peer".to_owned()),
        "/repo/b".to_owned(),
        None,
        None,
    );
    let _idle_1 = inner.create_session(
        Agent::Codex,
        Some("Idle 1".to_owned()),
        "/repo/c".to_owned(),
        None,
        None,
    );
    let _idle_2 = inner.create_session(
        Agent::Codex,
        Some("Idle 2".to_owned()),
        "/repo/d".to_owned(),
        None,
        None,
    );
    let consumer_idx = inner.find_session_index(&consumer.session.id).unwrap();
    let claude_idx = inner.find_session_index(&claude.session.id).unwrap();
    let root_b = set_session_worktree(&mut inner.sessions[claude_idx], "/repo/b");

    // Consumer has an active turn check (reconcilable state).
    inner.sessions[consumer_idx]
        .engram
        .active_turn_checks
        .push(open_turn_check("acp-check", "cargo test", "/repo/a"));

    // Claude session has only a foreground current-turn entry (not a hazard).
    let (claude_rt, _rx) = test_claude_runtime_handle("claude-fg");
    inner.sessions[claude_idx].runtime = SessionRuntime::Claude(claude_rt);
    inner.sessions[claude_idx].active_turn_generation = 3;
    inner.sessions[claude_idx]
        .claude_outstanding
        .entries
        .push_back(claude_entry(
            "claude-fg",
            "fg-1",
            3,
            false,
            false,
            vec![Some(root_b.clone())],
        ));

    inner.delegations.push(sample_delegation(
        "del-ro",
        &consumer.session.id,
        "ro-child",
        DelegationWritePolicy::ReadOnly,
    ));
    inner.delegations.push(sample_delegation(
        "del-rw",
        &consumer.session.id,
        "rw-child",
        writable_policy(),
    ));

    // Cold call builds the session index once, evaluates only the 1 Claude
    // session, and skips delegation scanning because the foreground entry is
    // not a hazard.
    let ((), cold) =
        observe_engram_hazard_scans(|| engram_reconcile_claude_consumer(&mut inner, consumer_idx));
    assert_eq!(cold.session_index_visits, inner.sessions.len());
    assert_eq!(cold.session_hazard_evals, 1);
    assert_eq!(cold.delegation_scans, 0);

    // Steady-state repeat performs zero index visits and zero delegation scans.
    let ((), steady) =
        observe_engram_hazard_scans(|| engram_reconcile_claude_consumer(&mut inner, consumer_idx));
    assert_eq!(steady.session_index_visits, 0);
    assert_eq!(steady.session_hazard_evals, 1);
    assert_eq!(steady.delegation_scans, 0);

    // Mutating only the consumer session refreshes only that 1 dirty index.
    inner.sessions[consumer_idx].active_turn_generation += 1;
    let ((), single_dirty) =
        observe_engram_hazard_scans(|| engram_reconcile_claude_consumer(&mut inner, consumer_idx));
    assert_eq!(single_dirty.session_index_visits, 1);
    assert_eq!(single_dirty.session_hazard_evals, 1);
    assert_eq!(single_dirty.delegation_scans, 0);

    // Promoting Claude's entry to background activates a hazard in root_b:
    // the delegation index warms once, then steady-state calls scan 0
    // delegations and evaluate only the 1 Claude session.
    inner.sessions[claude_idx].claude_outstanding.entries[0].background = true;
    let ((), warm_delegations) =
        observe_engram_hazard_scans(|| engram_reconcile_claude_consumer(&mut inner, consumer_idx));
    assert_eq!(warm_delegations.session_index_visits, 1);
    assert_eq!(warm_delegations.session_hazard_evals, 1);
    assert_eq!(warm_delegations.delegation_scans, inner.delegations.len());

    let ((), warm_repeat) =
        observe_engram_hazard_scans(|| engram_reconcile_claude_consumer(&mut inner, consumer_idx));
    assert_eq!(warm_repeat.session_index_visits, 0);
    assert_eq!(warm_repeat.session_hazard_evals, 1);
    assert_eq!(warm_repeat.delegation_scans, 0);
    assert!(
        inner.sessions[consumer_idx].engram.active_turn_checks[0]
            .fenced_by_outstanding
            .is_none(),
        "background hazard in /repo/b must not fence check in /repo/a"
    );
}

#[test]
fn claude_hazards_preserve_own_cross_read_only_and_deleted_session_fencing_and_parity() {
    let mut inner = StateInner::new();
    let consumer = inner.create_session(
        Agent::Claude,
        Some("Consumer Claude".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let ro_claude = inner.create_session(
        Agent::Claude,
        Some("RO Reviewer".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let rw_claude = inner.create_session(
        Agent::Claude,
        Some("RW Peer".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let consumer_idx = inner.find_session_index(&consumer.session.id).unwrap();
    let ro_idx = inner.find_session_index(&ro_claude.session.id).unwrap();
    let rw_idx = inner.find_session_index(&rw_claude.session.id).unwrap();
    let root_a = set_session_worktree(&mut inner.sessions[consumer_idx], "/repo/a");
    set_session_worktree(&mut inner.sessions[ro_idx], "/repo/a");
    set_session_worktree(&mut inner.sessions[rw_idx], "/repo/a");
    let root_b = engram_path_key(FsPath::new("/repo/b"));

    inner.delegations.push(sample_delegation(
        "del-ro-child",
        &consumer.session.id,
        &ro_claude.session.id,
        DelegationWritePolicy::ReadOnly,
    ));

    // 1. Read-only delegation child with background work in root_a does NOT
    //    fence another session's check in root_a, but DOES fence its own check
    //    with OwnSession.
    inner.sessions[ro_idx]
        .claude_outstanding
        .entries
        .push_back(claude_entry(
            "ro-rt",
            "ro-bg",
            1,
            true,
            false,
            vec![Some(root_a.clone())],
        ));
    assert_hazards_parity(&mut inner);
    let cargo_test = engram_check_command("cargo test").expect("recognized cargo test");
    assert_eq!(
        engram_claude_start_cause(&mut inner, consumer_idx, "check-1", &cargo_test, &root_a),
        None
    );
    assert_eq!(
        engram_claude_start_cause(&mut inner, ro_idx, "ro-check", &cargo_test, &root_b),
        Some(ClaudeHazardCause::OwnSession)
    );
    assert_eq!(
        engram_claude_current_restriction(&mut inner, Some(consumer_idx), &root_a),
        None
    );

    // 2. Writable peer Claude session with background work in root_a fences
    //    consumer in root_a with OtherSession (and not in root_b).
    inner.sessions[rw_idx]
        .claude_outstanding
        .entries
        .push_back(claude_entry(
            "rw-rt",
            "rw-bg",
            1,
            true,
            false,
            vec![Some(root_a.clone())],
        ));
    assert_hazards_parity(&mut inner);
    let expected_other = ClaudeHazardCause::OtherSession {
        session_id: rw_claude.session.id.clone(),
        name: rw_claude.session.name.clone(),
    };
    assert_eq!(
        engram_claude_start_cause(&mut inner, consumer_idx, "check-1", &cargo_test, &root_a),
        Some(expected_other.clone())
    );
    assert_eq!(
        engram_claude_start_cause(&mut inner, consumer_idx, "check-1", &cargo_test, &root_b),
        None
    );
    assert_eq!(
        engram_claude_current_restriction(&mut inner, Some(consumer_idx), &root_a),
        Some(expected_other.clone())
    );

    // 3. Consumer's own top-level self_gate full launcher does not fence its
    //    own launch key, but fences any other check key with OwnSession (and
    //    appears ahead of rw_claude because consumer_idx < rw_idx).
    let full_gate =
        engram_check_command("node scripts/test-launcher.mjs full").expect("full launcher");
    inner.sessions[consumer_idx]
        .claude_outstanding
        .entries
        .push_back(claude_entry(
            "consumer-rt",
            "self-gate-key",
            1,
            true,
            true,
            vec![Some(root_b.clone())],
        ));
    assert_hazards_parity(&mut inner);
    assert_eq!(
        engram_claude_start_cause(
            &mut inner,
            consumer_idx,
            "self-gate-key",
            &full_gate,
            &root_b
        ),
        None
    );
    assert_eq!(
        engram_claude_start_cause(&mut inner, consumer_idx, "other-key", &cargo_test, &root_b),
        Some(ClaudeHazardCause::OwnSession)
    );
    // Current restriction ignores the queried session's own work and still
    // reports the writable peer in root_a.
    assert_eq!(
        engram_claude_current_restriction(&mut inner, Some(consumer_idx), &root_a),
        Some(expected_other)
    );

    // 4. Orphaned (deleted-session) work fences checks in root_b via
    //    DeletedSession and reconciles across live sessions. Because live
    //    sessions precede deleted ones in `engram_claude_hazards`, `rw_idx`
    //    sees `consumer` first in root_b, whereas `consumer` (ignoring its own
    //    work) and `root_c` (only orphaned work) see `DeletedSession`.
    let root_c = engram_path_key(FsPath::new("/repo/c"));
    let mut orphaned_work = ClaudeOutstandingWork::default();
    orphaned_work.entries.push_back(claude_entry(
        "dead-rt",
        "dead-bg",
        1,
        true,
        false,
        vec![Some(root_b.clone()), Some(root_c.clone())],
    ));
    inner.orphan_claude_work("deleted-session-1", &orphaned_work);
    assert_hazards_parity(&mut inner);
    inner.sessions[rw_idx]
        .engram
        .active_turn_checks
        .push(open_turn_check("rw-check-b", "cargo test", "/repo/b"));
    engram_reconcile_orphaned_claude_work(&mut inner, "deleted-session-1");
    assert_eq!(
        inner.sessions[rw_idx].engram.active_turn_checks[0].fenced_by_outstanding,
        Some(ClaudeHazardCause::DeletedSession {
            session_id: "deleted-session-1".to_owned(),
        })
    );
    assert_eq!(
        engram_claude_current_restriction(&mut inner, Some(rw_idx), &root_b),
        Some(ClaudeHazardCause::OtherSession {
            session_id: consumer.session.id.clone(),
            name: consumer.session.name.clone(),
        })
    );
    assert_eq!(
        engram_claude_current_restriction(&mut inner, Some(consumer_idx), &root_b),
        Some(ClaudeHazardCause::DeletedSession {
            session_id: "deleted-session-1".to_owned(),
        })
    );
    assert_eq!(
        engram_claude_current_restriction(&mut inner, Some(rw_idx), &root_c),
        Some(ClaudeHazardCause::DeletedSession {
            session_id: "deleted-session-1".to_owned(),
        })
    );
}

#[test]
fn hazard_caches_invalidate_on_delegation_in_place_edits_and_session_structural_changes() {
    let mut inner = StateInner::new();
    let filler = inner.create_session(
        Agent::Codex,
        Some("Filler".to_owned()),
        "/repo/x".to_owned(),
        None,
        None,
    );
    let peer_a = inner.create_session(
        Agent::Claude,
        Some("Peer A".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let peer_b = inner.create_session(
        Agent::Claude,
        Some("Peer B".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let peer_a_idx = inner.find_session_index(&peer_a.session.id).unwrap();
    let peer_b_idx = inner.find_session_index(&peer_b.session.id).unwrap();
    let root_a = set_session_worktree(&mut inner.sessions[peer_a_idx], "/repo/a");
    set_session_worktree(&mut inner.sessions[peer_b_idx], "/repo/a");
    inner.sessions[peer_a_idx]
        .claude_outstanding
        .entries
        .push_back(claude_entry(
            "peer-a-rt",
            "bg-a",
            1,
            true,
            false,
            vec![Some(root_a)],
        ));
    inner.delegations.push(sample_delegation(
        "del-1",
        &filler.session.id,
        &peer_a.session.id,
        DelegationWritePolicy::ReadOnly,
    ));

    // Warm caches: peer_a is read-only.
    assert_hazards_parity(&mut inner);
    assert!(!engram_session_may_write_cached(&mut inner, peer_a_idx));
    assert!(engram_session_may_write_cached(&mut inner, peer_b_idx));

    // In-place write_policy edit at unchanged delegation vec length invalidates
    // the cache immediately.
    inner.delegations[0].write_policy = writable_policy();
    let (may_write, counts) =
        observe_engram_hazard_scans(|| engram_session_may_write_cached(&mut inner, peer_a_idx));
    assert!(may_write);
    assert_eq!(counts.delegation_scans, 1);
    assert_hazards_parity(&mut inner);

    // In-place child_session_id reassignment at unchanged length updates both
    // old and new child sessions.
    inner.delegations[0].write_policy = DelegationWritePolicy::ReadOnly;
    inner.delegations[0].child_session_id = peer_b.session.id.clone();
    assert!(engram_session_may_write_cached(&mut inner, peer_a_idx));
    let (peer_b_writes, cached_counts) =
        observe_engram_hazard_scans(|| engram_session_may_write_cached(&mut inner, peer_b_idx));
    assert!(!peer_b_writes);
    assert_eq!(cached_counts.delegation_scans, 0);
    assert_hazards_parity(&mut inner);

    // Structural session removal shifts peer_a and peer_b indices down by 1;
    // the session index must rebuild cleanly and stay in parity.
    let filler_idx = inner.find_session_index(&filler.session.id).unwrap();
    inner.sessions.remove(filler_idx);
    let new_peer_a_idx = inner.find_session_index(&peer_a.session.id).unwrap();
    assert_ne!(new_peer_a_idx, peer_a_idx);
    let (hazards, structural_counts) =
        observe_engram_hazard_scans(|| engram_claude_hazards(&mut inner));
    assert_eq!(structural_counts.session_index_visits, inner.sessions.len());
    assert_eq!(hazards, engram_claude_hazards_uncached(&inner));
    assert!(matches!(
        hazards.as_slice(),
        [EngramClaudeHazard {
            owner: EngramHazardOwner::Session { index, .. },
            ..
        }] if *index == new_peer_a_idx
    ));
}

#[test]
fn overlap_and_other_writer_checks_reuse_caches_and_preserve_parity() {
    let mut inner = StateInner::new();
    let holder = inner.create_session(
        Agent::Codex,
        Some("Holder".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let writer = inner.create_session(
        Agent::Gemini,
        Some("Writer".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let ro_child = inner.create_session(
        Agent::Codex,
        Some("RO Child".to_owned()),
        "/repo/a".to_owned(),
        None,
        None,
    );
    let holder_idx = inner.find_session_index(&holder.session.id).unwrap();
    let writer_idx = inner.find_session_index(&writer.session.id).unwrap();
    let ro_idx = inner.find_session_index(&ro_child.session.id).unwrap();
    let root_a = set_session_worktree(&mut inner.sessions[holder_idx], "/repo/a");
    set_session_worktree(&mut inner.sessions[writer_idx], "/repo/a");
    set_session_worktree(&mut inner.sessions[ro_idx], "/repo/a");

    inner.delegations.push(sample_delegation(
        "del-ro",
        &holder.session.id,
        &ro_child.session.id,
        DelegationWritePolicy::ReadOnly,
    ));
    inner.delegations.push(sample_delegation(
        "del-rw",
        &holder.session.id,
        "other-rw",
        writable_policy(),
    ));

    // Only ro_child is in a turn: read-only delegation child never counts as
    // another writer, and repeat calls scan 0 delegations and 0 sessions.
    inner.sessions[ro_idx].session.status = SessionStatus::Active;
    assert_eq!(
        engram_other_writer_cause_cached(&mut inner, holder_idx, &root_a),
        engram_other_writer_cause(&inner, holder_idx, &root_a)
    );
    assert!(engram_other_writer_cause_cached(&mut inner, holder_idx, &root_a).is_none());
    let (repeat_cause, repeat_counts) = observe_engram_hazard_scans(|| {
        engram_other_writer_cause_cached(&mut inner, holder_idx, &root_a)
    });
    assert!(repeat_cause.is_none());
    assert_eq!(repeat_counts.session_index_visits, 0);
    assert_eq!(repeat_counts.delegation_scans, 0);

    // Activating writable `writer` matches both cached and uncached identically.
    inner.sessions[writer_idx].session.status = SessionStatus::Active;
    let cached = engram_other_writer_cause_cached(&mut inner, holder_idx, &root_a);
    let uncached = engram_other_writer_cause(&inner, holder_idx, &root_a);
    assert_eq!(cached, uncached);
    assert!(
        cached
            .as_deref()
            .is_some_and(|line| line.contains(&writer.session.id))
    );

    // Overlap marking: when holder has no open checks, repeated calls reuse
    // cached delegation & session state with zero scans.
    let ((), no_check_counts) = observe_engram_hazard_scans(|| {
        engram_mark_checks_overlapped_by(&mut inner, writer_idx, EngramWriterAct::Presence)
    });
    assert_eq!(no_check_counts.session_index_visits, 0);
    assert_eq!(no_check_counts.delegation_scans, 0);

    // Add an open check on holder: ro_child does not mark it overlapped, while
    // writable `writer` does.
    inner.sessions[holder_idx]
        .engram
        .active_turn_checks
        .push(open_turn_check("holder-check", "cargo test", "/repo/a"));
    engram_mark_checks_overlapped_by(&mut inner, ro_idx, EngramWriterAct::Presence);
    assert!(!inner.sessions[holder_idx].engram.active_turn_checks[0].overlapped);

    let ((), mark_counts) = observe_engram_hazard_scans(|| {
        engram_mark_checks_overlapped_by(&mut inner, writer_idx, EngramWriterAct::Presence)
    });
    assert_eq!(mark_counts.delegation_scans, 0);
    assert!(inner.sessions[holder_idx].engram.active_turn_checks[0].overlapped);
    assert!(
        inner.sessions[holder_idx].engram.active_turn_checks[0]
            .overlap_cause
            .as_deref()
            .is_some_and(|cause| cause.contains(&writer.session.id))
    );
}

#[test]
fn acp_tool_call_completion_reuses_hazard_caches_without_full_scans() {
    let state = test_app_state();
    let temp_root = TestTempRoot::create("acp-hazard-cache");
    let workdir = temp_root.path().to_string_lossy().into_owned();

    let (acp_session_id, claude_session_id) = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let acp = inner.create_session(
            Agent::Gemini,
            Some("ACP Worker".to_owned()),
            workdir.clone(),
            None,
            None,
        );
        let peer_1 = inner.create_session(
            Agent::Codex,
            Some("Idle 1".to_owned()),
            workdir.clone(),
            None,
            None,
        );
        let peer_2 = inner.create_session(
            Agent::Claude,
            Some("Peer Claude".to_owned()),
            "/repo/other".to_owned(),
            None,
            None,
        );
        let acp_idx = inner.find_session_index(&acp.session.id).unwrap();
        inner.sessions[acp_idx]
            .engram
            .active_turn_checks
            .push(open_turn_check("open-check", "cargo test", &workdir));
        inner.delegations.push(sample_delegation(
            "del-ro-1",
            &acp.session.id,
            &peer_1.session.id,
            DelegationWritePolicy::ReadOnly,
        ));
        inner.delegations.push(sample_delegation(
            "del-rw-1",
            &acp.session.id,
            "other-child",
            writable_policy(),
        ));
        (acp.session.id, peer_2.session.id)
    };

    // With no other-session checks and no Claude hazards, even the cold first
    // ACP tool completion scans 0 delegations.
    let mut recorder = SessionRecorder::new(state.clone(), acp_session_id);
    let (_, cold_no_hazard_counts) = observe_engram_hazard_scans(|| {
        recorder
            .command_completed_with_exit(
                "acp-tool-1",
                "echo one",
                "one",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .expect("first ACP tool completion recorded")
    });
    assert_eq!(cold_no_hazard_counts.delegation_scans, 0);
    assert_eq!(cold_no_hazard_counts.session_hazard_evals, 0);

    // Add a background Claude hazard in another worktree: the next ACP tool
    // completion warms the delegation index once and evaluates only the 1
    // Claude session.
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let claude_idx = inner.find_session_index(&claude_session_id).unwrap();
        let other_root = set_session_worktree(&mut inner.sessions[claude_idx], "/repo/other");
        inner.sessions[claude_idx]
            .claude_outstanding
            .entries
            .push_back(claude_entry(
                "claude-peer-rt",
                "peer-bg",
                1,
                true,
                false,
                vec![Some(other_root)],
            ));
    }
    let (_, warm_counts) = observe_engram_hazard_scans(|| {
        recorder
            .command_completed_with_exit(
                "acp-tool-2",
                "echo two",
                "two",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .expect("second ACP tool completion recorded")
    });
    assert_eq!(warm_counts.delegation_scans, 2);
    assert_eq!(warm_counts.session_hazard_evals, 1);

    // Subsequent ACP tool completions on the same session must scan 0
    // delegations and visit at most the 1 mutated ACP session row (never
    // rescanning unrelated sessions).
    let (_, steady_counts) = observe_engram_hazard_scans(|| {
        recorder
            .command_completed_with_exit(
                "acp-tool-3",
                "echo three",
                "three",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .expect("third ACP tool completion recorded")
    });
    assert_eq!(steady_counts.delegation_scans, 0);
    assert!(
        steady_counts.session_index_visits <= 1,
        "expected at most 1 dirty session visit, got {}",
        steady_counts.session_index_visits
    );
    assert_eq!(steady_counts.session_hazard_evals, 1);
}
