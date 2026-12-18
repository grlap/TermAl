// Ordinary queue selection and Resume. Stored authorization history is not
// a dispatch prerequisite, and unknown provider delivery is never replayed.

use super::queued_turn_owner::QueuedTurnOwner;
use crate::prompt_queue::prompt_delivery::{
    PromptDeliveryDisposition, PromptRuntimeWrite, prompt_delivery_resume_holds,
};
use crate::prompt_queue::queued_prompt_durability::queued_prompt_durability_content;
use crate::session::{QueuedPromptRecord, QueuedPromptSource};
use crate::state::{SessionRecord, StateInner};
use std::collections::HashSet;

pub(crate) fn ordinary_queue_entry_is_runnable(
    record: &SessionRecord,
    queued: &QueuedPromptRecord,
) -> bool {
    queued.promotion_disposition_known
        && (queued.promoted_message_index.is_none()
            || promoted_entry_is_proven_unsent(record, queued)
            // Its explicit Resume owns the new write-ahead attempt even
            // after that attempt changes Pending to HandingOff.
            || prompt_delivery_resume_holds(record, &queued.pending_prompt.id)
            || restored_wait_reserves_position(record, queued))
        && !queued.engram_ordinary_handoff
        && record
            .prompt_deliveries
            .get(&queued.pending_prompt.id)
            .is_none_or(|delivery| {
                matches!(
                    delivery.disposition,
                    PromptDeliveryDisposition::Pending | PromptDeliveryDisposition::HandingOff
                ) && delivery.turn_generation.is_none()
            })
}

// A promoted entry still in the queue is runnable only on positive proof
// that its provider attempt never began, as a host shutdown restores it: a
// Pending receipt with no turn, no started hand-off and no runtime write,
// plus an acknowledged durability hold of exactly this content. Only a
// continuation of that selection can retain its position during handoff.
fn promoted_entry_is_proven_unsent(record: &SessionRecord, queued: &QueuedPromptRecord) -> bool {
    let prompt_id = &queued.pending_prompt.id;
    record
        .prompt_deliveries
        .get(prompt_id)
        .is_some_and(|delivery| {
            delivery.disposition == PromptDeliveryDisposition::Pending
                && delivery.turn_generation.is_none()
                && !delivery.federation_handoff_started
                && delivery.runtime_write == PromptRuntimeWrite::Untracked
        })
        && record
            .queued_prompt_durability_holds
            .get(prompt_id)
            .is_some_and(|hold| {
                hold.acknowledged
                    && hold.failure.is_none()
                    && hold.content == queued_prompt_durability_content(queued)
            })
}

/// An automatic drain selected a proven-unsent native head restored by
/// shutdown. Keep that position until this write settles. This is local to
/// the process and never permits crossing a pause.
#[derive(Clone, Debug)]
pub(super) struct RestoredWaitAttempt {
    session_id: String,
    owner: QueuedTurnOwner,
    attempt: u32,
    row_nonce: String,
}

impl RestoredWaitAttempt {
    pub(super) fn capture(
        record: &SessionRecord,
        id: &str,
        write_ahead: &str,
    ) -> Option<Box<Self>> {
        let mut owner = QueuedTurnOwner::capture(record)?;
        let delivery = record.prompt_deliveries.get(id)?;
        let wait = delivery.wait_resume.as_ref()?;
        let hold = record.queued_prompt_durability_holds.get(id)?;
        // capture selected this promoted Pending head through
        // promoted_entry_is_proven_unsent, including the exact content proof.
        if owner.prompt_id != id
            || owner.promoted_message_index.is_none()
            || !record.is_local_session()
            || record.runtime_stop_in_progress
            || record.orchestrator_auto_dispatch_blocked
            || delivery.disposition != PromptDeliveryDisposition::Pending
            || delivery.federation_operation.is_some()
            || hold.wait_key.as_ref() != Some(&wait.key)
        {
            return None;
        }
        owner.write_ahead = Some(write_ahead.to_owned());
        Some(Box::new(Self {
            session_id: record.session.id.clone(),
            owner,
            attempt: delivery.attempt.saturating_add(1),
            row_nonce: hold.nonce.clone(),
        }))
    }
}

// Selection retains the FIFO barrier even when the permission has just
// expired. ACK and promotion both check the permission separately below.
fn restored_wait_reserves_position(record: &SessionRecord, queued: &QueuedPromptRecord) -> bool {
    let id = &queued.pending_prompt.id;
    let Some(delivery) = record.prompt_deliveries.get(id) else {
        return false;
    };
    let Some(attempt) = delivery
        .wait_resume
        .as_ref()
        .and_then(|wait| wait.restored_attempt.as_ref())
    else {
        return false;
    };
    delivery.disposition == PromptDeliveryDisposition::HandingOff
        && attempt.session_id == record.session.id
        && attempt.owner.prompt_id == *id
        && attempt.attempt == delivery.attempt
        && attempt.owner.write_ahead.as_ref() == Some(&delivery.write_ahead)
}

pub(super) fn restored_wait_allows_dispatch(record: &SessionRecord, id: &str) -> bool {
    let delivery = &record.prompt_deliveries[id];
    let Some(wait) = &delivery.wait_resume else {
        return true;
    };
    let Some(attempt) = &wait.restored_attempt else {
        return true;
    };
    let Some(position) = ordinary_queue_position(record) else {
        return false;
    };
    let head = &record.queued_prompts[position];
    head.pending_prompt.id == id
        && restored_wait_reserves_position(record, head)
        && record.is_local_session()
        && !record.runtime_stop_in_progress
        && !record.orchestrator_auto_dispatch_blocked
        && delivery.resume.is_none()
        && delivery.federation_operation.is_none()
        && !delivery.federation_handoff_started
        && delivery.runtime_write == PromptRuntimeWrite::Untracked
        && delivery.turn_generation.is_none()
        && attempt.owner.matches(record)
        && record
            .queued_prompt_durability_holds
            .get(id)
            .is_some_and(|hold| {
                hold.acknowledged
                    && hold.failure.is_none()
                    && hold.nonce == attempt.row_nonce
                    && hold.wait_key.as_ref() == Some(&wait.key)
                    && hold.content == queued_prompt_durability_content(head)
            })
}

pub(crate) fn ordinary_queue_position(record: &SessionRecord) -> Option<usize> {
    record
        .queued_prompts
        .iter()
        .position(|queued| ordinary_queue_entry_is_runnable(record, queued))
}

pub(crate) fn queue_has_orphaned_workflow(record: &SessionRecord) -> bool {
    record
        .queued_prompts
        .iter()
        .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
        .find(|queued| !queued.source.is_mailbox())
        .is_some_and(|queued| {
            queued.source == QueuedPromptSource::Orchestrator
                && !record
                    .engram
                    .named_root_continuations
                    .contains_key(&queued.pending_prompt.id)
        })
}

pub(crate) fn dispatch_queue_position(inner: &StateInner, index: usize) -> Option<usize> {
    ordinary_queue_position(&inner.sessions[index])
}

// Resource resets retain their own exclusion independently of observation.
pub(crate) fn session_resource_reset_in_progress(
    inner: &StateInner,
    record: &SessionRecord,
) -> bool {
    if inner.engram_project_resets.owners.is_empty() {
        return false;
    }
    let mut current = record;
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(current.session.id.as_str()) {
            return false;
        }
        if let Some(project_id) = current.session.project_id.as_deref() {
            return inner.engram_project_resets.contains(project_id);
        }
        if !inner.delegation_inventory_complete() {
            return false;
        }
        let Some(parent) = inner
            .delegations
            .iter()
            .find(|delegation| delegation.child_session_id == current.session.id)
            .and_then(|delegation| inner.find_session_index(&delegation.parent_session_id))
        else {
            return false;
        };
        current = &inner.sessions[parent];
    }
}
