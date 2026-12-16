// Behavioral witnesses for the naming-time shared-worktree warning
// (`src/engram/source/roots/shared_worktree_warning.rs`). Mounted inside
// `engram_source_root_naming.rs` so it shares the naming fixtures without
// expanding that file further.
use super::*;

fn held_claim_for(
    binding: &EngramControlWorkBinding,
    short_ref: &str,
    focused: bool,
    with_control_binding: bool,
) -> EngramHeldClaim {
    EngramHeldClaim {
        work_id: binding.work_id.clone(),
        short_ref: short_ref.to_owned(),
        claim_id: binding.claim_id.clone(),
        claim_fence: binding.claim_fence,
        focused,
        control_binding: with_control_binding.then(|| binding.clone()),
    }
}

fn add_second_worktree(root: &FsPath, name: &str) -> PathBuf {
    let second = root.join(".worktrees").join(name);
    run_git_test_command(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            name,
            second.to_str().expect("UTF-8 fixture path"),
        ],
    );
    second
}

#[test]
fn naming_a_second_held_claim_on_one_worktree_warns_with_applicable_remedy() {
    let label = "shared-worktree-warn-held";
    let claimed = EOCheckedTurn::idle(label, true);
    let worktree = naming_worktree(&claimed.root);
    let other_worktree = add_second_worktree(&claimed.root, "separate-wt");

    let first_binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let second_binding = test_control_work_binding("shared-second", 1);
    let third_binding = test_control_work_binding("shared-separate", 1);
    claimed.transport.register_named_root_run(&second_binding);
    claimed.transport.register_named_root_run(&third_binding);

    // Positive control: naming the first claim on a clean worktree emits no
    // shared-worktree warning.
    let first_resp = request_naming(&claimed, label, Some(&worktree), vec![naming_claim(label)])
        .expect("first root named");
    assert!(
        !first_resp.notice.contains("Warning:") && !first_resp.notice.contains("ambiguous"),
        "unexpected warning on first name: {}",
        first_resp.notice
    );

    // Naming a second live held claim onto the same worktree succeeds and warns
    // beforehand, naming the earlier work/claim/generation and offering clear
    // when the earlier claim has an active control binding.
    let mut held_both = naming_claim(label);
    held_both
        .items
        .push(held_claim_for(&second_binding, "w-shared-two", false, true));
    claimed
        .transport
        .replace_held_claims([Ok(held_both.clone())]);
    let second_resp = claimed
        .state
        .name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-shared-two".to_owned(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("second root named with warning");
    for expected in [
        "Warning: this worktree is also named by another held claim",
        &first_binding.claim_id,
        "generation 1",
        "refused as ambiguous",
        "no run credits an ambiguous claim",
        "Use separate worktrees, or clear the other name with termal_name_source_root",
    ] {
        assert!(
            second_resp.notice.contains(expected),
            "missing `{expected}` in notice: {}",
            second_resp.notice
        );
    }

    // When the earlier held claim has no active control binding (e.g., pending
    // handoff offer), the warning must not promise clearing it.
    let held_pending_handoff = EngramHeldClaims {
        items: vec![
            held_claim_for(&first_binding, "w-shared-one", false, false),
            held_claim_for(&second_binding, "w-shared-two", true, true),
        ],
        omitted: 0,
    };
    claimed
        .transport
        .replace_held_claims([Ok(held_pending_handoff)]);
    let rechecked = claimed
        .state
        .name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-shared-two".to_owned(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("kept name warns accurately for pending handoff");
    assert!(
        rechecked.notice.contains("no active control binding"),
        "{}",
        rechecked.notice
    );
    assert!(
        rechecked
            .notice
            .contains("clearing a held claim requires an active control binding"),
        "{}",
        rechecked.notice
    );
    assert!(
        !rechecked.notice.contains("clear the other name"),
        "must not offer clearing an unclearable claim: {}",
        rechecked.notice
    );

    // An inherited (foreign-named) held claim whose `control_binding` is null
    // (for example, while a handoff offer is pending or the run is inactive)
    // still triggers the shared-worktree warning without offering clear.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let first_entry = inner
            .engram_work_source_roots
            .iter_mut()
            .find(|entry| entry.work_id == first_binding.work_id)
            .expect("first entry present");
        first_entry.named_by_session = "earlier-holder-session".to_owned();
    }
    claimed.transport.replace_held_claims([Ok(EngramHeldClaims {
        items: vec![
            held_claim_for(&first_binding, "w-shared-one", false, false),
            held_claim_for(&second_binding, "w-shared-two", true, true),
        ],
        omitted: 0,
    })]);
    let inherited_null = claimed
        .state
        .name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-shared-two".to_owned(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("kept name warns for inherited held claim with null binding");
    assert!(
        inherited_null
            .notice
            .contains("Warning: this worktree is also named by another held claim")
            && inherited_null.notice.contains(&first_binding.claim_id)
            && inherited_null.notice.contains("no active control binding")
            && inherited_null
                .notice
                .contains("clearing a held claim requires an active control binding"),
        "{}",
        inherited_null.notice
    );

    // Exact-recovery duplicate path (`validate_published_selection`) also
    // surfaces the shared-worktree warning on the already-named response.
    let second_gen = second_resp.generation;
    let second_event = {
        let inner = claimed.state.inner.lock().unwrap();
        inner
            .engram_named_root_journal
            .iter()
            .find(|journal| journal.claim_id == second_binding.claim_id)
            .and_then(|journal| journal.confirmed.as_ref())
            .expect("second confirmed journal")
            .0
            .clone()
    };
    {
        let mut guard = claimed.transport.named_roots.lock().unwrap();
        let roots = guard.as_mut().unwrap();
        let mut latest = roots.latest[&second_binding.claim_id].clone();
        latest.as_object_mut().unwrap().retain(|name, _| {
            matches!(
                name.as_str(),
                "event" | "position" | "generation" | "kind" | "workspace_id" | "named_at"
            )
        });
        let cut = latest["position"].clone();
        let proof = json!({
            "project_id": second_event.root.store.project_id,
            "work_id": second_event.root.work_id,
            "run_id": second_binding.run_id,
            "root_execution_id": second_binding.root_execution_id,
            "claim_id": second_binding.claim_id,
            "run": {"state": "active", "generation": roots.run_generations[&second_binding.run_id]},
            "claim": {
                "state": "active",
                "holder": claimed.session_id,
                "fence": second_event.root.claim_fence,
                "expires_at": "2099-01-01T00:00:00Z"
            },
            "named_root": {
                "state": "bound",
                "generation": second_event.root.generation,
                "workspace_id": second_event.root.root,
                "named_at": second_event.root.named_at
            },
            "latest_event": latest,
            "read_cut": cut,
        });
        roots
            .root_reads
            .insert(second_binding.claim_id.clone(), proof);
    }
    claimed.record_mut(|record| record.engram.work_binding = Some(second_binding.clone()));
    claimed
        .transport
        .set_current_work_binding(Some(second_binding.clone()));
    claimed.transport.replace_held_claims([
        Ok(EngramHeldClaims {
            items: vec![
                held_claim_for(&first_binding, "w-shared-one", false, false),
                held_claim_for(&second_binding, "w-shared-two", true, true),
            ],
            omitted: 0,
        }),
        Ok(EngramHeldClaims {
            items: vec![
                held_claim_for(&first_binding, "w-shared-one", false, false),
                held_claim_for(&second_binding, "w-shared-two", true, true),
            ],
            omitted: 0,
        }),
    ]);
    let recovered = claimed
        .state
        .name_or_recover_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-shared-two".to_owned(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
            Some(second_gen),
        )
        .expect("exact recovery on published selection warns on shared worktree");
    assert!(
        recovered.notice.contains("already names")
            && recovered
                .notice
                .contains("Warning: this worktree is also named by another held claim")
            && recovered.notice.contains(&first_binding.claim_id),
        "{}",
        recovered.notice
    );

    // Naming a third claim onto a separate worktree emits no shared warning.
    let mut held_three = held_both;
    held_three
        .items
        .push(held_claim_for(&third_binding, "w-separate", false, true));
    claimed.transport.replace_held_claims([Ok(held_three)]);
    let separate_resp = claimed
        .state
        .name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-separate".to_owned(),
                path: Some(Some(other_worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("separate worktree named");
    assert!(
        !separate_resp.notice.contains("Warning:") && !separate_resp.notice.contains("ambiguous"),
        "separate worktree must not warn: {}",
        separate_resp.notice
    );
}

#[test]
fn naming_on_worktree_classifies_omitted_unheld_own_and_unheld_foreign_siblings() {
    let label = "shared-worktree-sibling-kinds";
    let claimed = EOCheckedTurn::idle(label, true);
    let worktree = naming_worktree(&claimed.root);
    let first_binding = claimed.record_mut(|record| record.engram.work_binding.clone().unwrap());
    let second_binding = test_control_work_binding("sibling-second", 1);
    claimed.transport.register_named_root_run(&second_binding);

    request_naming(&claimed, label, Some(&worktree), vec![naming_claim(label)])
        .expect("first root named");

    // Case 1: truncated held list (`omitted > 0`) cannot rule out the earlier
    // entry, so naming warns that registration will be refused while uncertain.
    let held_omitted = EngramHeldClaims {
        items: vec![held_claim_for(&second_binding, "w-sib-two", true, true)],
        omitted: 1,
    };
    claimed.transport.replace_held_claims([Ok(held_omitted)]);
    let omitted_resp = claimed
        .state
        .name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-sib-two".to_owned(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("named under omitted held list");
    assert!(
        omitted_resp
            .notice
            .contains("could not be ruled out because Engram omitted other held claims"),
        "{}",
        omitted_resp.notice
    );
    assert!(
        omitted_resp.notice.contains(&first_binding.claim_id),
        "{}",
        omitted_resp.notice
    );

    // Case 2: complete held list (`omitted == 0`) proving caller no longer
    // holds the earlier own-named entry explains launcher vs declared behavior
    // without falsely claiming clear is always available.
    let held_only_second = EngramHeldClaims {
        items: vec![held_claim_for(&second_binding, "w-sib-two", true, true)],
        omitted: 0,
    };
    claimed
        .transport
        .replace_held_claims([Ok(held_only_second.clone())]);
    let unheld_own_resp = claimed
        .state
        .name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-sib-two".to_owned(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("kept name with unheld own sibling");
    assert!(
        unheld_own_resp
            .notice
            .contains("earlier retained name you created")
            && unheld_own_resp.notice.contains(
                "if that earlier claim has ended (not handed off to another live holder)"
            ),
        "{}",
        unheld_own_resp.notice
    );
    assert!(
        !unheld_own_resp.notice.contains("Warning:"),
        "proven-unheld own sibling should emit a note, not a held-conflict warning: {}",
        unheld_own_resp.notice
    );

    // Case 3: unheld entry named by another session with a complete held list
    // does not conflict for this session and emits no warning or note.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let first_entry = inner
            .engram_work_source_roots
            .iter_mut()
            .find(|entry| entry.work_id == first_binding.work_id)
            .expect("first entry present");
        first_entry.named_by_session = "another-session".to_owned();
    }
    claimed
        .transport
        .replace_held_claims([Ok(held_only_second)]);
    let foreign_unheld_resp = claimed
        .state
        .name_engram_source_root(
            &claimed.session_id,
            EngramSourceRootRequest {
                work: "w-sib-two".to_owned(),
                path: Some(Some(worktree.to_string_lossy().into_owned())),
            },
        )
        .expect("kept name with unheld foreign sibling");
    assert!(
        !foreign_unheld_resp.notice.contains("Warning:")
            && !foreign_unheld_resp.notice.contains("earlier retained name"),
        "unheld foreign sibling must not warn: {}",
        foreign_unheld_resp.notice
    );
}
