// Naming a worktree already named by the same session for another work succeeds
// with a warning notice naming the earlier work, claim, and generation, while
// registered test runs from that worktree still fail closed with 409 ambiguous
// named roots. Another session's name on the same worktree adds no such notice.
use super::handoff_done::{SessionAwareHeldClaimsTransport, held_claim_for};
use super::*;

fn second_held_claim(label: &str) -> (EngramControlWorkBinding, EngramHeldClaim) {
    let binding = EngramControlWorkBinding {
        root_execution_id: format!("root-exec-{label}"),
        work_id: format!("work-{label}"),
        run_id: format!("run-{label}"),
        work_revision: 1,
        claim_id: format!("claim-{label}"),
        claim_fence: 1,
    };
    let held = EngramHeldClaim {
        work_id: binding.work_id.clone(),
        short_ref: format!("w-{label}"),
        claim_id: binding.claim_id.clone(),
        claim_fence: binding.claim_fence,
        focused: true,
        control_binding: Some(binding.clone()),
    };
    (binding, held)
}

fn committed_run_directory(worktree: &FsPath, session: &str, run_id: &str) -> PathBuf {
    let output = Command::new("git")
        .args(["-C", worktree.to_str().unwrap(), "rev-parse", "--git-dir"])
        .output()
        .expect("git rev-parse --git-dir should run");
    assert!(output.status.success(), "git rev-parse --git-dir failed");
    let git_dir = String::from_utf8(output.stdout).expect("utf-8 git-dir");
    let git_dir_path = PathBuf::from(git_dir.trim());
    let resolved_git_dir = if git_dir_path.is_absolute() {
        git_dir_path
    } else {
        worktree.join(git_dir_path)
    };
    let directory = resolved_git_dir.join("review-runs").join(run_id);
    fs::create_dir_all(&directory).expect("review-runs directory should create");
    let request = json!({
        "runId": run_id,
        "root": worktree.to_string_lossy(),
        "full": true,
        "input": "commit",
        "stages": [{ "name": "rust-tests" }],
        "owner": session,
        "started": "2026-10-14T01:00:00.000Z",
        "creatorPid": std::process::id(),
        "detached": true,
    });
    fs::write(directory.join("request.json"), request.to_string())
        .expect("request.json should write");
    directory
}

#[test]
fn naming_a_second_claim_on_the_same_worktree_warns_and_registration_refuses() {
    let (turn, tree) = root_fixture("shared-worktree-warning-t1");
    let first = request_fixture_name(&turn, Some(&tree)).expect("first naming should succeed");
    let entry_a = turn.state.inner.lock().unwrap().engram_work_source_roots[0].clone();
    assert_eq!(entry_a.generation, first.generation);
    assert!(
        !first.notice.contains("also named for work"),
        "first name on an unshared worktree should carry no shared-worktree warning: {}",
        first.notice
    );

    let binding_a = {
        let inner = turn.state.inner.lock().unwrap();
        engram_named_root_association(&inner, &entry_a)
            .cloned()
            .expect("first naming should record canonical association")
    };
    let mut held_a = held_claim_for(&entry_a, Some(binding_a), entry_a.claim_fence);
    held_a.focused = false;
    let (binding_b, held_b) = second_held_claim("second");
    turn.record_mut(|record| {
        record.engram.work_binding = Some(binding_b.clone());
        record.engram.named_root = Some(EngramNamedRootState::None);
    });
    turn.transport
        .enable_named_roots(&turn.session_id, &binding_b);
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry_a.store.project_id);
    transport.set_held(&turn.session_id, vec![held_a, held_b.clone()]);

    let second = turn
        .state
        .name_engram_source_root(
            &turn.session_id,
            EngramSourceRootRequest {
                work: held_b.short_ref.clone(),
                path: Some(Some(tree.to_string_lossy().into_owned())),
            },
        )
        .expect("second naming on the same worktree must succeed with a warning");

    for expected in [
        "also named for work",
        &entry_a.work_id,
        &entry_a.claim_id,
        &format!("generation {}", entry_a.generation),
        "refused",
        "separate worktree",
    ] {
        assert!(
            second.notice.contains(expected),
            "second naming notice must contain `{expected}`: {}",
            second.notice
        );
    }

    let run_id = "test-shared-worktree-warning-t1";
    let directory = committed_run_directory(&tree, &turn.session_id, run_id);
    let error = turn
        .state
        .register_test_run(
            &turn.session_id,
            RegisterTestRunRequest {
                run_id: run_id.to_owned(),
                run_directory: directory.to_string_lossy().into_owned(),
            },
        )
        .err()
        .expect("registered test run on a worktree named for two claims must refuse");
    assert_eq!(error.status, StatusCode::CONFLICT);
    for expected in [
        "ambiguous named roots",
        &entry_a.work_id,
        &entry_a.claim_id,
        &format!("generation {}", entry_a.generation),
        &held_b.work_id,
        &held_b.claim_id,
        &format!("generation {}", second.generation),
        "Clear the earlier name or use separate worktrees.",
    ] {
        assert!(
            error.message.contains(expected),
            "registration refusal must contain `{expected}`: {}",
            error.message
        );
    }
}

#[test]
fn naming_a_worktree_named_by_another_session_adds_no_shared_worktree_warning() {
    let (turn, tree) = root_fixture("shared-worktree-warning-t2");
    request_fixture_name(&turn, Some(&tree)).expect("first session naming should succeed");
    let (entry_a, project) = {
        let inner = turn.state.inner.lock().unwrap();
        let entry = inner.engram_work_source_roots[0].clone();
        let project = inner
            .sessions
            .iter()
            .find(|record| record.session.id == turn.session_id)
            .and_then(|record| record.session.project_id.clone())
            .expect("project id");
        (entry, project)
    };
    let other_session =
        create_test_project_session(&turn.state, Agent::Codex, &project, &turn.root);
    let binding_a = {
        let inner = turn.state.inner.lock().unwrap();
        engram_named_root_association(&inner, &entry_a)
            .cloned()
            .expect("first naming should record canonical association")
    };
    let held_a = held_claim_for(&entry_a, Some(binding_a), entry_a.claim_fence);
    let (binding_b, held_b) = second_held_claim("other-session");
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let record = inner.session_mut(&other_session).unwrap();
        record.engram.work_binding = Some(binding_b.clone());
        record.engram.named_root = Some(EngramNamedRootState::None);
    }
    turn.transport
        .enable_named_roots(&other_session, &binding_b);
    let transport = SessionAwareHeldClaimsTransport::install(&turn, &entry_a.store.project_id);
    transport.set_held(&turn.session_id, vec![held_a]);
    transport.set_held(&other_session, vec![held_b.clone()]);

    let second = turn
        .state
        .name_engram_source_root(
            &other_session,
            EngramSourceRootRequest {
                work: held_b.short_ref.clone(),
                path: Some(Some(tree.to_string_lossy().into_owned())),
            },
        )
        .expect("another session naming the worktree should succeed");
    assert!(
        !second.notice.contains("also named for work"),
        "another session's name must not trigger a shared-worktree warning: {}",
        second.notice
    );
    assert!(
        !second.notice.contains(&entry_a.work_id) && !second.notice.contains(&entry_a.claim_id),
        "another session's work/claim must not leak into this session's notice: {}",
        second.notice
    );
}
