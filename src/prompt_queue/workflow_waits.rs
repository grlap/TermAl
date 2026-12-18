// Workflow Stop closes native promotion and the last provider enqueue for
// every member before the first runtime shutdown. Queue and runtime custody
// stay with the existing receipts and deferred handoff callbacks.
use super::{PromptDeliveryDisposition as Disposition, QueuedTurnOwner, wait_delivery};
use crate::session::{DeferredStopCallback, RuntimeToken};
use crate::state::{AppState, StateInner};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default)]
pub(super) struct MemberStop {
    instances: BTreeSet<String>,
    drain: Option<Drain>,
    // A member need not have a session Stop claim yet. Keep its prepared
    // command out of the callbacks belonging to such a claim.
    handoff: Option<DeferredStopCallback>,
}

#[derive(Clone, Debug)]
pub(crate) struct Drain {
    owner: QueuedTurnOwner,
    row_nonce: String,
    attempt: bool,
    // The write-ahead callback normally returns an unpromoted head to
    // Pending. Transfer that responsibility before replaying the drain.
    callback_returned: bool,
}

pub(crate) fn begin(inner: &mut StateInner, index: usize) {
    let instance = &inner.orchestrator_instances[index];
    for member in &instance.session_instances {
        inner
            .wait_rows
            .stopping
            .entry(member.session_id.clone())
            .or_default()
            .instances
            .insert(instance.id.clone());
    }
}

// Retire the exact member's deferred authority in the same critical
// section as withdrawal, also on a partially successful Workflow Stop.
pub(crate) fn withdrawn(inner: &mut StateInner, instance: &str, session: &str) {
    let stops = &mut inner.wait_rows.stopping;
    if let Some(stop) = stops.get_mut(session)
        && stop.instances.remove(instance)
    {
        stop.drain = None;
        stop.handoff = None;
        if stop.instances.is_empty() {
            stops.remove(session);
        }
    }
}

pub(crate) fn hold_handoff(inner: &mut StateInner, session: &str, callback: DeferredStopCallback) {
    inner
        .wait_rows
        .stopping
        .get_mut(session)
        .expect("guarded member")
        .handoff = Some(callback);
}

pub(crate) fn guards_handoff(inner: &StateInner, index: usize, turn: u64) -> bool {
    let record = &inner.sessions[index];
    inner
        .wait_rows
        .stopping
        .get(&record.session.id)
        .is_some_and(|stop| !stop.instances.is_empty())
        && record.native_wait_before_send(turn)
}

// Called at both gates. A promotion probe by itself never grants a wake.
pub(super) fn hold(
    inner: &mut StateInner,
    index: usize,
    id: &str,
    promote: bool,
    activation: Option<&QueuedTurnOwner>,
) -> bool {
    let record = &inner.sessions[index];
    let Some(stop) = inner.wait_rows.stopping.get_mut(&record.session.id) else {
        return false;
    };
    if stop.instances.is_empty() {
        return false;
    }
    let delivery = &record.prompt_deliveries[id];
    let Some(wait) = &delivery.wait_resume else {
        return false;
    };
    let attempt = delivery.disposition == Disposition::HandingOff;
    if promote
        || record.runtime_stop_in_progress
        || delivery.turn_generation.is_some()
        || (attempt
            && (!delivery.write_ahead_acknowledged
                || wait.stop_generation != record.runtime_stop_generation))
        || (!attempt && delivery.disposition != Disposition::Pending)
    {
        return true;
    }
    // While Pending keep the actual row callback (or an independent
    // drain). A receipt owns the release only once the write begins.
    let owner = attempt
        .then(|| wait.attempt_release())
        .flatten()
        .or_else(|| activation.cloned())
        .or_else(|| QueuedTurnOwner::capture(record));
    if let Some(owner) = owner
        && owner.prompt_id == id
        && owner.matches(record)
        && (!record.orchestrator_auto_dispatch_blocked || owner.receipt_resume.is_some())
        && let Some(row) = record.queued_prompt_durability_holds.get(id)
        && row.acknowledged
        && row.wait_key.as_ref() == Some(&wait.key)
    {
        let owner = match &stop.drain {
            Some(old) if old.row_nonce == row.nonce && old.attempt == attempt => {
                wait_delivery::combine_activations(record, &owner, &old.owner)
            }
            _ => owner,
        };
        let returned = !attempt
            || stop.drain.as_ref().is_some_and(|old| {
                old.callback_returned && old.owner.write_ahead == owner.write_ahead
            });
        stop.drain = Some(Drain {
            owner,
            row_nonce: row.nonce.clone(),
            attempt,
            callback_returned: returned,
        });
    }
    true
}

pub(crate) enum Release {
    Drain(String, Box<Drain>),
    Handoff(String, RuntimeToken, DeferredStopCallback),
}

impl Release {
    pub(crate) fn run(self, state: &AppState) {
        match self {
            Self::Handoff(session, token, callback) => {
                state.replay_deferred_runtime_stop_callbacks(&session, &token, vec![callback]);
            }
            Self::Drain(session, drain) => {
                let Drain {
                    owner,
                    attempt,
                    row_nonce: nonce,
                    ..
                } = *drain;
                let id = owner.prompt_id.clone();
                let proof = owner.write_ahead.clone().expect("receipted drain");
                let kind = {
                    let inner = state.inner.lock().expect("state mutex poisoned");
                    inner.indexed_session(&session).and_then(|index| {
                        let record = &inner.sessions[index];
                        let row = record.queued_prompt_durability_holds.get(&id)?;
                        if !row.acknowledged
                            || row.nonce != nonce
                            || record.runtime_stop_in_progress
                            || !owner.matches(record)
                        {
                            return None;
                        }
                        wait_delivery::queued_kind(record, &id)
                    })
                };
                if let Some(kind) = kind {
                    if owner.receipt_resume.is_some() {
                        state.dispatch_after_write_ahead(&session, &id, &proof, Some(owner));
                    } else {
                        state.wake_receipted_owner(&session, owner, Some(kind));
                    }
                }
                if attempt {
                    state.return_unpromoted_write_ahead_to_pending(&session, &id, &proof);
                }
            }
        }
    }
}

pub(super) enum Cleanup {
    ReturnToPending,
    AwaitStop,
    Retry(Release),
}

// Either the original ACK callback or the last failed Stop can be first.
// The last to finish owns the one continuation. A successful Stop has
// already withdrawn the receipt and removed its deferred drain.
pub(super) fn take_cleanup(
    inner: &mut StateInner,
    session: &str,
    id: &str,
    proof: &str,
) -> Cleanup {
    let stops = &mut inner.wait_rows.stopping;
    let Some(stop) = stops.get_mut(session) else {
        return Cleanup::ReturnToPending;
    };
    let Some(drain) = stop.drain.as_mut() else {
        return Cleanup::ReturnToPending;
    };
    if !drain.attempt
        || drain.owner.prompt_id != id
        || drain.owner.write_ahead.as_deref() != Some(proof)
    {
        return Cleanup::ReturnToPending;
    }
    drain.callback_returned = true;
    if !stop.instances.is_empty() {
        return Cleanup::AwaitStop;
    }
    let drain = stop.drain.take().expect("matched deferred attempt");
    stops.remove(session);
    Cleanup::Retry(Release::Drain(session.to_owned(), Box::new(drain)))
}

impl AppState {
    pub(crate) fn finish_workflow_waits(&self, instance_id: &str) -> Vec<Release> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let mut releases = Vec::new();
        let members: Vec<_> = inner
            .wait_rows
            .stopping
            .iter_mut()
            .filter_map(|(session, stop)| {
                (stop.instances.remove(instance_id) && stop.instances.is_empty())
                    .then(|| session.clone())
            })
            .collect();
        for session in members {
            let Some(mut stop) = inner.wait_rows.stopping.remove(&session) else {
                continue;
            };
            let Some(index) = inner.indexed_session(&session) else {
                continue;
            };
            let record = &inner.sessions[index];
            if let Some(drain) = stop.drain.take()
                && wait_delivery::unsent(record, &drain.owner.prompt_id)
                && drain.owner.write_ahead.as_ref()
                    == Some(&record.prompt_deliveries[&drain.owner.prompt_id].write_ahead)
            {
                if drain.callback_returned {
                    releases.push(Release::Drain(session.clone(), Box::new(drain)));
                } else {
                    inner.wait_rows.stopping.insert(
                        session.clone(),
                        MemberStop {
                            drain: Some(drain),
                            ..Default::default()
                        },
                    );
                }
            }
            if let Some(callback) = stop.handoff.take() {
                let record = &inner.sessions[index];
                let turn = callback.active_turn_generation();
                if turn == record.active_turn_generation
                    && record.native_wait_before_send(turn)
                    && let Some(token) = record.runtime.runtime_token()
                {
                    releases.push(Release::Handoff(session, token, callback));
                }
            }
        }
        releases
    }
}
