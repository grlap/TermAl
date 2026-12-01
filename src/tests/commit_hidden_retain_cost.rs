// Work done under StateInner by the per-commit hidden-session retention
// pass (`retain_hidden_source_observation_sessions`) on a large retained
// population of hidden delegation children. Correctness tests verify exact
// equivalence with the per-session reference on a small duty population, and
// the scaling test guards deterministic per-element visit bounds for both the
// indexed discovery phase and per-covered-hidden subtree deferral without
// elapsed-time thresholds.

use super::*;

fn delegation_for(parent: &str, child: &str, id: String, workdir: &str) -> DelegationRecord {
    DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id,
        parent_session_id: parent.to_owned(),
        child_session_id: child.to_owned(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Completed,
        title: "Retained child".to_owned(),
        prompt: "Review.".to_owned(),
        cwd: workdir.to_owned(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        created_at: stamp_now(),
        started_at: Some(stamp_now()),
        completed_at: Some(stamp_now()),
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        base_revision: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: 0,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    }
}

/// `parents` visible sessions, each with `children_per_parent` hidden
/// delegation children. Returns the state and the visible parent ids.
fn hidden_population(parents: usize, children_per_parent: usize) -> (AppState, Vec<String>) {
    let state = test_app_state();
    let workdir = state.default_workdir.clone();
    let mut parent_ids = Vec::new();
    {
        let mut inner = state.inner.lock().unwrap();
        for _ in 0..parents {
            let parent = inner
                .create_session(
                    Agent::Codex,
                    Some("Parent".into()),
                    workdir.clone(),
                    None,
                    None,
                )
                .session
                .id
                .clone();
            for _ in 0..children_per_parent {
                let child = inner
                    .create_session(
                        Agent::Codex,
                        Some("Child".into()),
                        workdir.clone(),
                        None,
                        None,
                    )
                    .session
                    .id
                    .clone();
                let last = inner
                    .sessions
                    .last_mut()
                    .expect("newly created child session must exist");
                assert_eq!(last.session.id, child);
                last.hidden = true;
                let id = inner.next_delegation_id();
                inner
                    .delegations
                    .push(delegation_for(&parent, &child, id, &workdir));
            }
            parent_ids.push(parent);
        }
        assert!(inner.delegation_inventory_complete());
    }
    (state, parent_ids)
}

/// The pass as it was before the duty/ancestor index: every hidden session
/// takes the full per-session retention. Kept here as the reference oracle.
fn reference_hidden_retention(inner: &mut StateInner) {
    if !inner.delegation_inventory_complete() {
        return;
    }
    let hidden: Vec<String> = inner
        .sessions
        .iter()
        .filter(|record| record.hidden)
        .map(|record| record.session.id.clone())
        .collect();
    for session_id in hidden {
        inner.defer_source_observation_removal(&session_id);
    }
}

/// Deterministic tree population: per visible parent, a hidden child and a
/// hidden grandchild under it. Duties sit on a grandchild, a hidden child, a
/// visible parent and an unrelated visible session, in a fixed pattern, so the
/// same ids carry the same duties in every state built by this function.
fn duty_population() -> AppState {
    let state = test_app_state();
    let workdir = state.default_workdir.clone();
    let mut inner = state.inner.lock().unwrap();
    for parent_index in 0..12 {
        let parent = inner
            .create_session(
                Agent::Codex,
                Some("Parent".into()),
                workdir.clone(),
                None,
                None,
            )
            .session
            .id
            .clone();
        let mut above = parent.clone();
        for depth in 0..2 {
            let child = inner
                .create_session(
                    Agent::Codex,
                    Some("Child".into()),
                    workdir.clone(),
                    None,
                    None,
                )
                .session
                .id
                .clone();
            let index = inner.find_session_index(&child).unwrap();
            inner.sessions[index].hidden = true;
            // Grandchild duty on every third tree, child duty on every fifth.
            if (depth == 1 && parent_index % 3 == 0) || (depth == 0 && parent_index % 5 == 0) {
                inner.sessions[index].engram.source_root_bind_owner = Some(Uuid::new_v4());
            }
            let id = inner.next_delegation_id();
            inner
                .delegations
                .push(delegation_for(&above, &child, id, &workdir));
            above = child;
        }
        if parent_index % 7 == 0 {
            let index = inner.find_session_index(&parent).unwrap();
            inner.sessions[index].engram.source_root_bind_owner = Some(Uuid::new_v4());
        }
    }
    let lone = inner
        .create_session(Agent::Codex, Some("Unrelated".into()), workdir, None, None)
        .session
        .id
        .clone();
    let index = inner.find_session_index(&lone).unwrap();
    inner.sessions[index].engram.source_root_bind_owner = Some(Uuid::new_v4());
    drop(inner);
    state
}

fn retention_image(inner: &StateInner) -> Vec<(String, bool, bool, bool, String)> {
    inner
        .sessions
        .iter()
        .map(|record| {
            (
                record.session.id.clone(),
                record.hidden,
                record.engram.observation_delete_requested,
                record.orchestrator_auto_dispatch_blocked,
                record.session.preview.clone(),
            )
        })
        .collect()
}

#[test]
fn hidden_retention_pass_matches_the_per_session_reference_exactly() {
    let indexed = duty_population();
    let reference = duty_population();
    let mut indexed_inner = indexed.inner.lock().unwrap();
    let mut reference_inner = reference.inner.lock().unwrap();
    assert_eq!(
        retention_image(&indexed_inner),
        retention_image(&reference_inner)
    );
    indexed_inner.retain_hidden_source_observation_sessions();
    reference_hidden_retention(&mut reference_inner);
    let after = retention_image(&indexed_inner);
    assert_eq!(after, retention_image(&reference_inner));
    // The fixture must exercise both outcomes: some hidden sessions retained
    // (made visible and marked), and some left hidden and untouched.
    assert!(
        after
            .iter()
            .any(|(_, hidden, requested, _, _)| !hidden && *requested)
    );
    assert!(
        after
            .iter()
            .any(|(_, hidden, requested, _, _)| *hidden && !requested)
    );
}

#[test]
fn hidden_retention_keeps_a_hidden_ancestor_of_a_deep_duty_and_leaves_clean_trees_hidden() {
    let state = duty_population();
    let mut inner = state.inner.lock().unwrap();
    inner.retain_hidden_source_observation_sessions();
    let inner = &*inner;
    let record = |id: &str| &inner.sessions[inner.find_session_index(id).unwrap()];
    let subtree_has_duty = |root: &str| {
        source_observation_removal_set(inner, root)
            .iter()
            .any(|id| {
                let member = record(id);
                runtime_observation_has_removal_duty(member)
                    || member.engram.source_root_bind_owner.is_some()
            })
    };
    // Every hidden session in this fixture is a delegation child; the
    // visible parents never are.
    let was_hidden = |id: &str| inner.delegations.iter().any(|d| d.child_session_id == id);
    for delegation in &inner.delegations {
        let child = record(&delegation.child_session_id);
        // A hidden session whose subtree holds a duty is retained together
        // with its whole subtree, so a clean child of such a hidden parent is
        // retained too; a child with neither stays hidden and untouched.
        let expected = subtree_has_duty(&delegation.child_session_id)
            || (was_hidden(&delegation.parent_session_id)
                && subtree_has_duty(&delegation.parent_session_id));
        assert_eq!(!child.hidden, expected, "child {}", child.session.id);
        assert_eq!(child.engram.observation_delete_requested, expected);
    }
}

#[test]
fn hidden_retention_pass_work_stays_bounded_on_large_hidden_populations() {
    // Test two sizes including the live-shaped ~8,800-session population
    // (8,400 hidden delegation children). Each population first runs idle
    // (proving the single-scan early return with zero delegation/deferral work),
    // then adds a duty frontier that grows with `parents` (1 duty per 50
    // parents: 2 duties at 100 parents, 8 duties at 400 parents) to verify:
    // 1. Indexed discovery visits stay strictly linear: O(sessions + delegations)
    //    counted per element inside each loop.
    // 2. Subtree deferral runs only for covered hidden sessions (`k` leaves,
    //    visiting `k * delegations` rows and `2 * k` session lookups) rather
    //    than every hidden session (`hidden * delegations`).
    for (parents, children) in [(100, 20), (400, 21)] {
        let (state, _) = hidden_population(parents, children);
        let mut inner = state.inner.lock().unwrap();
        let sessions = inner.sessions.len();
        let delegations = inner.delegations.len();
        let hidden_before = inner.sessions.iter().filter(|record| record.hidden).count();

        let idle_work = measure_hidden_retention_pass(&mut inner);
        assert_eq!(idle_work.indexed_session_visits, sessions);
        assert_eq!(idle_work.indexed_delegation_visits, 0);
        assert_eq!(idle_work.ancestor_edge_visits, 0);
        assert_eq!(idle_work.deferred_removals, 0);
        assert_eq!(idle_work.deferral_delegation_visits, 0);
        assert_eq!(idle_work.deferral_session_lookups, 0);
        assert_eq!(
            inner.sessions.iter().filter(|record| record.hidden).count(),
            hidden_before
        );

        let expected_duties = parents / 50;
        let stride = hidden_before / expected_duties;
        let duty_indices: Vec<usize> = inner
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, record)| record.hidden)
            .map(|(index, _)| index)
            .step_by(stride)
            .take(expected_duties)
            .collect();
        assert_eq!(duty_indices.len(), expected_duties);
        for &index in &duty_indices {
            inner.sessions[index].engram.source_root_bind_owner = Some(Uuid::new_v4());
        }

        let work = measure_hidden_retention_pass(&mut inner);
        // Indexed discovery phase: two session passes + one delegation pass +
        // one ancestor edge per leaf duty.
        assert_eq!(work.indexed_session_visits, 2 * sessions);
        assert_eq!(work.indexed_delegation_visits, delegations);
        assert_eq!(work.ancestor_edge_visits, expected_duties);
        assert!(
            work.indexed_units() <= 2 * sessions + 2 * delegations,
            "indexed discovery exceeded O(sessions + delegations): {work:?}"
        );

        // Subtree deferral phase: bounded strictly by covered hidden sessions
        // (`expected_duties` leaf deferrals), not `hidden_before`.
        assert_eq!(work.deferred_removals, expected_duties);
        assert_eq!(
            work.deferral_delegation_visits,
            expected_duties * delegations
        );
        assert_eq!(work.deferral_session_lookups, 2 * expected_duties);

        for &index in &duty_indices {
            assert!(!inner.sessions[index].hidden);
            assert!(inner.sessions[index].engram.observation_delete_requested);
        }
        assert_eq!(
            inner.sessions.iter().filter(|record| record.hidden).count(),
            hidden_before - expected_duties
        );
    }
}
