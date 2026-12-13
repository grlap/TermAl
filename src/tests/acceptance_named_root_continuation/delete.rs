use super::*;
use crate::prompt_queue::{PROMPT_DELIVERY_SETTLED_LIMIT, keep_delivery_history_of_removed_row};

#[test]
fn delete_releases_an_unsent_opening_even_when_its_receipt_is_pruned() {
    let (fixture, _former, tree, _) = handoff_adopter("delete-unsent-named-opening");
    fixture.name_root(&fixture.binding.work_id, Some(&tree));
    fixture.wait_for_queued_durability_settled();
    let (prompt_id, started) = promote_the_queued_continuation_unsent(&fixture);
    let session_id = &fixture.turn.session_id;
    let state = &fixture.turn.state;
    fixture.turn.record_mut(|record| {
        let mut historical = started.queued.clone();
        historical.engram_ordinary_handoff = true;
        for index in 0..PROMPT_DELIVERY_SETTLED_LIMIT {
            let id = format!("dismissed-{index}");
            historical.pending_prompt.id = id.clone();
            record.queued_prompts.push_back(historical.clone());
            assert!(keep_delivery_history_of_removed_row(record, &id));
            record.queued_prompts.pop_back();
        }
        assert_eq!(
            record.prompt_deliveries[&prompt_id].disposition,
            PromptDeliveryDisposition::HandingOff
        );
    });
    let refusal = state
        .kill_session(session_id)
        .err()
        .expect("Delete retains the promoted trace");
    assert!(refusal.message.contains("still active"));
    let pause = fixture
        .turn
        .record(|record| record.queue_pause_reason.clone());
    assert!(pause.is_some());

    fixture.set_held_claims(vec![fixture.focused_claim()]);
    let outcome = state.deliver_queued_turn_dispatch(started);
    assert!(matches!(
        outcome,
        TurnDispatchDeliveryOutcome::Held { error: None }
    ));
    fixture.assert_no_provider_prompt_dispatched();
    fixture.turn.record(|record| {
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert!(record.engram.observation_delete_requested);
        assert!(record.orchestrator_auto_dispatch_blocked);
        assert_eq!(record.queue_pause_reason, pause);
        assert!(!record.prompt_deliveries.contains_key(&prompt_id));
        assert!(record.engram.unadmitted_active_turn.is_none());
    });
    state
        .kill_session(session_id)
        .expect("Delete can finish without Stop");
}
