use super::*;
use crate::engram::named_root::{EngramNamedRootReadRefusal, engram_named_root_run_retired};

#[derive(Clone, Copy)]
enum EarlierRun {
    Restored,
    RestoredAfterClaimRetirement,
    RestoredFromLaterOrdinal,
    HeldAfterRestore,
    Present,
}

#[test]
fn source_root_naming_recovers_a_restored_run_at_the_same_ordinal() {
    assert_named_root_ordinal_boundary(EarlierRun::Restored);
}

#[test]
fn source_root_naming_keeps_a_previously_retired_selection_until_replacement() {
    assert_named_root_ordinal_boundary(EarlierRun::RestoredAfterClaimRetirement);
}

#[test]
fn source_root_naming_recovers_a_restored_run_at_a_lower_ordinal() {
    assert_named_root_ordinal_boundary(EarlierRun::RestoredFromLaterOrdinal);
}

#[test]
fn source_root_naming_refuses_to_retire_an_earlier_run_with_live_custody() {
    assert_named_root_ordinal_boundary(EarlierRun::HeldAfterRestore);
}

#[test]
fn source_root_naming_refuses_a_conflicting_run_before_sending_a_binding() {
    assert_named_root_ordinal_boundary(EarlierRun::Present);
}

fn assert_named_root_ordinal_boundary(scenario: EarlierRun) {
    let label = match scenario {
        EarlierRun::Restored => "naming-restored-ordinal",
        EarlierRun::RestoredAfterClaimRetirement => "naming-restored-retired-ordinal",
        EarlierRun::RestoredFromLaterOrdinal => "naming-restored-lower-ordinal",
        EarlierRun::HeldAfterRestore => "naming-restored-held-ordinal",
        EarlierRun::Present => "naming-conflicting-ordinal",
    };
    let claimed = EOCheckedTurn::idle(label, true);
    let worktree = naming_worktree(&claimed.root);
    let mut held = naming_claim(label);
    let earlier = held.items[0].control_binding.as_ref().unwrap().clone();
    if matches!(scenario, EarlierRun::RestoredFromLaterOrdinal) {
        claimed
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .run_generations
            .insert(earlier.run_id.clone(), 2);
    }
    let original = request_naming(&claimed, label, Some(&worktree), vec![held.clone()]).unwrap();
    let store = naming_store(&claimed);
    if matches!(scenario, EarlierRun::RestoredAfterClaimRetirement) {
        // A definitive claim refusal can retire a run while its selection
        // and the acknowledged ordinal still remain.
        let mut inner = claimed.state.inner.lock().unwrap();
        let history = inner
            .engram_work_naming_history
            .iter_mut()
            .find(|history| history.store == store && history.work_id == earlier.work_id)
            .unwrap();
        history.retire_recovery_run(
            &earlier,
            EngramNamedRootReadRefusal::ClaimNotCurrentForRun,
            &store,
            "the claim does not belong to the run",
        );
    }
    let mut current = test_control_work_binding("replacement-after-snapshot", 1);
    current.work_id = earlier.work_id.clone();
    held.items[0].claim_id = current.claim_id.clone();
    held.items[0].claim_fence = current.claim_fence;
    held.items[0].control_binding = Some(current.clone());
    {
        let mut roots = claimed.transport.named_roots.lock().unwrap();
        let roots = roots.as_mut().unwrap();
        if !matches!(scenario, EarlierRun::Present) {
            // The planning snapshot retains the item identity, but its first
            // native claim starts another run at ordinal 1.
            *roots = Default::default();
            roots.project_id = Some(store.project_id.clone());
            roots.root_read_errors.insert(
                earlier.claim_id.clone(),
                json!({"code":"named_root_read_refused",
                    "message":"the run is unknown in this store", "reason":"run_unknown"}),
            );
        } else {
            // A contradictory response from a store that still knows the
            // original run must not get permission to bind the replacement.
            roots.run_generations.insert(current.run_id.clone(), 1);
        }
        roots.work_session_read_reply = Some(Ok(ordinary_naming_reply(&claimed)));
    }
    claimed
        .transport
        .enable_named_roots(&claimed.session_id, &current);
    claimed
        .transport
        .set_current_work_binding(Some(current.clone()));

    if matches!(scenario, EarlierRun::HeldAfterRestore) {
        let project = claimed.record(|record| record.session.project_id.clone().unwrap());
        let previous_holder =
            create_test_project_session(&claimed.state, Agent::Codex, &project, &claimed.root);
        let mut inner = claimed.state.inner.lock().unwrap();
        inner
            .session_mut(&previous_holder)
            .unwrap()
            .engram
            .work_binding = Some(earlier.clone());
    }
    let disposition_ran = Arc::new(Mutex::new(false));
    let disposition_refusal = match scenario {
        EarlierRun::Restored => Some(EngramNamedRootReadRefusal::RunUnknown),
        EarlierRun::RestoredAfterClaimRetirement => {
            Some(EngramNamedRootReadRefusal::ClaimNotCurrentForRun)
        }
        _ => None,
    };
    if let Some(refusal) = disposition_refusal {
        let host = claimed.state.clone();
        let trace = disposition_ran.clone();
        let work = current.work_id.clone();
        let old_claim = earlier.claim_id.clone();
        let new_claim = current.claim_id.clone();
        let store = store.clone();
        claimed
            .state
            .inner
            .lock()
            .unwrap()
            .test_engram_authority_ack_boundary = Some(Arc::new(move |phase| {
            if phase != "before_naming_selection" {
                return;
            }
            {
                let inner = host.inner.lock().unwrap();
                let old_root = engram_work_source_root_for_claim(
                    &inner.engram_work_source_roots,
                    &store,
                    &work,
                    &old_claim,
                )
                .unwrap();
                assert_eq!(
                    engram_named_root_run_retired(&inner, old_root),
                    Some(refusal)
                );
                assert!(
                    engram_root_journal(&inner.engram_named_root_journal, &store, &new_claim)
                        .is_some_and(|journal| journal.pending.is_some())
                );
            }
            host.run_engram_named_root_disposition_pass(host.engram_budget_clock().now(), &|_| {
                None
            });
            *trace.lock().unwrap() = true;
        }));
    }
    let result = request_naming(&claimed, label, Some(&worktree), vec![held]);
    claimed
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
    let writes = claimed
        .transport
        .requests()
        .into_iter()
        .filter(|request| {
            request.request["operation"] == "named_root_bind"
                && request.request["claim_id"] == current.claim_id.as_str()
        })
        .count();
    if matches!(
        scenario,
        EarlierRun::Restored
            | EarlierRun::RestoredAfterClaimRetirement
            | EarlierRun::RestoredFromLaterOrdinal
    ) {
        if disposition_refusal.is_some() {
            assert!(*disposition_ran.lock().unwrap());
        }
        let named = result.unwrap();
        assert_eq!(writes, 1);
        assert!(named.generation > original.generation);
        let inner = claimed.state.inner.lock().unwrap();
        assert!(
            engram_work_source_root_for_claim(
                &inner.engram_work_source_roots,
                &store,
                &current.work_id,
                &current.claim_id,
            )
            .is_some()
        );
        assert!(!engram_authority_work_unresolved(
            &inner,
            &store,
            &current.work_id
        ));
        let history = inner
            .engram_work_naming_history
            .iter()
            .find(|history| history.store == store && history.work_id == current.work_id)
            .unwrap();
        assert!(history.run_is_retired(&earlier));
        assert!(history.proofs.iter().any(|proof| proof.binding == earlier));
        assert_eq!(history.frontier.as_ref().unwrap().run_id, current.run_id);
        assert!(
            engram_root_journal(&inner.engram_named_root_journal, &store, &current.claim_id)
                .is_some_and(|journal| journal.pending.is_none())
        );
    } else {
        let refused = result.unwrap_err();
        assert_eq!(refused.status, StatusCode::CONFLICT, "{refused:?}");
        let expected = if matches!(scenario, EarlierRun::HeldAfterRestore) {
            "retains a session binding"
        } else {
            "conflicting run ordinal"
        };
        assert!(refused.message.contains(expected), "{refused:?}");
        assert_eq!(writes, 0);
        let inner = claimed.state.inner.lock().unwrap();
        assert!(inner.engram_work_naming_history.iter().any(|history| {
            history.store == store
                && history.work_id == current.work_id
                && !history.run_is_retired(&earlier)
        }));
        assert!(
            engram_root_journal(&inner.engram_named_root_journal, &store, &current.claim_id)
                .is_none()
        );
    }
}
