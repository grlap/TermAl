// Running orchestrator instance lifecycle handling.
//
// Once an orchestrator instance is created (see `mod.rs`
// for `create_orchestrator_instance`), it enters a state machine
// that this file owns the transitions for:
//
// - **pause** / **resume** (`pause_orchestrator_instance`,
//   `resume_orchestrator_instance`) — user-initiated halt/restart
//   that freezes auto-dispatch without tearing down child sessions.
// - **stop** — multi-phase teardown: `begin_orchestrator_stop` marks
//   the instance stopping and kills its child sessions;
//   `note_stopped_orchestrator_session` tracks completions as they
//   arrive; `finish_orchestrator_stop` finalizes the instance once
//   all children have reported stopped; `stop_orchestrator_instance`
//   is the user-facing API that composes the phases and waits.
// - **pending transitions** — orchestrators queue transitions
//   between their child templates asynchronously;
//   `resume_pending_orchestrator_transitions` re-fires any queued
//   transitions at boot (see `state/boot.rs`), and
//   `accept_next_pending_orchestrator_transition` drains one at a
//   time during normal operation.
//
// Supporting snapshots (`stopping_orchestrator_ids_snapshot`,
// `stopping_orchestrator_session_ids_snapshot`) exist so external
// subsystems (the turn dispatcher, the session message delta path)
// can cheaply check "is this session part of a stopping orchestrator?"
// without relocking state on every event.
// `prune_pending_transitions_for_stopped_orchestrator_sessions`
// drops queued transitions whose source session went away during a
// stop. `is_session_not_running_conflict` is a small predicate used
// by the stop cascade to distinguish expected vs unexpected errors.
//
// The per-template transition machinery that decides *what* happens
// on each transition (model switches, prompt injection, branching)
// lives in `src/orchestrators/transitions.rs`. This file owns the
// instance-level state machine that routes transitions into that
// machinery.

use crate::api::deliver_turn_dispatch;
use crate::engram::unadmitted::engram_opening_waits_for_predecessor;
use crate::orchestrators::transitions::{
    acknowledge_pending_orchestrator_transition, build_orchestrator_destination_prompt,
    mark_deadlocked_orchestrator_instances, next_pending_transition_action,
};
use crate::orchestrators::{
    OrchestratorInstanceStatus, PendingTransitionAction, stamp_orchestrator_template_now,
};
use crate::session::{
    SessionRuntime, clear_stopped_orchestrator_queued_prompts, queue_orchestrator_prompt_on_record,
    record_has_archived_codex_thread,
};
use crate::state::{AppState, SESSION_NOT_RUNNING_CONFLICT_MESSAGE, StopSessionOptions};
use crate::turns::stamp_now;
use crate::wire::{ApiError, PendingPrompt, SessionStatus, StateResponse};
use anyhow::{Result, anyhow};
use axum::http::StatusCode;
use std::collections::{HashMap, HashSet};

impl AppState {
    /// Pauses orchestrator instance.
    pub(crate) fn pause_orchestrator_instance(
        &self,
        instance_id: &str,
    ) -> Result<StateResponse, ApiError> {
        if let Some(target) = self.remote_orchestrator_target(instance_id)? {
            return self.proxy_remote_pause_orchestrator_instance(target);
        }
        let snapshot = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let (revision, orchestrators) = {
                let instance = inner
                    .orchestrator_instances
                    .iter_mut()
                    .find(|instance| instance.id == instance_id)
                    .ok_or_else(|| ApiError::not_found("orchestrator instance not found"))?;
                match instance.status {
                    OrchestratorInstanceStatus::Running => {
                        instance.status = OrchestratorInstanceStatus::Paused;
                    }
                    OrchestratorInstanceStatus::Paused => {
                        return Err(ApiError::conflict("orchestrator is already paused"));
                    }
                    OrchestratorInstanceStatus::Stopped => {
                        return Err(ApiError::conflict("stopped orchestrators cannot be paused"));
                    }
                }
                let revision = self
                    .commit_persisted_delta_locked(&mut inner)
                    .map_err(|err| {
                        ApiError::internal(format!("failed to persist orchestrator state: {err:#}"))
                    })?;
                (revision, inner.orchestrator_instances.clone())
            };
            self.publish_orchestrators_updated(&inner, revision, orchestrators);
            self.immutable_state_snapshot_locked(&inner)
        };
        Ok(snapshot.materialize())
    }

    /// Resumes orchestrator instance.
    pub(crate) fn resume_orchestrator_instance(
        &self,
        instance_id: &str,
    ) -> Result<StateResponse, ApiError> {
        if let Some(target) = self.remote_orchestrator_target(instance_id)? {
            return self.proxy_remote_resume_orchestrator_instance(target);
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (revision, orchestrators) = {
            let instance = inner
                .orchestrator_instances
                .iter_mut()
                .find(|instance| instance.id == instance_id)
                .ok_or_else(|| ApiError::not_found("orchestrator instance not found"))?;
            match instance.status {
                OrchestratorInstanceStatus::Paused => {
                    instance.status = OrchestratorInstanceStatus::Running;
                }
                OrchestratorInstanceStatus::Running => {
                    return Err(ApiError::conflict("orchestrator is already running"));
                }
                OrchestratorInstanceStatus::Stopped => {
                    return Err(ApiError::conflict(
                        "stopped orchestrators cannot be resumed",
                    ));
                }
            }
            let revision = self
                .commit_persisted_delta_locked(&mut inner)
                .map_err(|err| {
                    ApiError::internal(format!("failed to persist orchestrator state: {err:#}"))
                })?;
            (revision, inner.orchestrator_instances.clone())
        };
        self.publish_orchestrators_updated(&inner, revision, orchestrators);
        // Transition dispatch reacquires StateInner and can deliver runtime I/O.
        drop(inner);
        self.resume_pending_orchestrator_transitions()
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to resume orchestrator transitions: {err:#}"
                ))
            })?;
        let snapshot = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            self.immutable_state_snapshot_locked(&inner)
        };
        Ok(snapshot.materialize())
    }

    /// Begins orchestrator stop.
    pub(crate) fn begin_orchestrator_stop(&self, instance_id: &str) -> Result<(), ApiError> {
        let mut stopping = self
            .stopping_orchestrator_ids
            .lock()
            .expect("orchestrator stop mutex poisoned");
        if !stopping.insert(instance_id.to_owned()) {
            return Err(ApiError::conflict(
                "orchestrator stop is already in progress",
            ));
        }
        drop(stopping);
        self.stopping_orchestrator_session_ids
            .lock()
            .expect("orchestrator stop session mutex poisoned")
            .insert(instance_id.to_owned(), HashSet::new());

        let result = (|| {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let instance_index = inner
                .orchestrator_instances
                .iter()
                .position(|instance| instance.id == instance_id)
                .ok_or_else(|| ApiError::not_found("orchestrator instance not found"))?;
            if inner.orchestrator_instances[instance_index].status
                == OrchestratorInstanceStatus::Stopped
            {
                return Err(ApiError::conflict("orchestrator is already stopped"));
            }
            let mut active_session_ids = inner.orchestrator_instances[instance_index]
                .session_instances
                .iter()
                .filter_map(|session_instance| {
                    inner
                        .find_session_index(&session_instance.session_id)
                        .and_then(|session_index| {
                            let record = &inner.sessions[session_index];
                            if matches!(
                                record.session.status,
                                SessionStatus::Active | SessionStatus::Approval
                            ) && !matches!(record.runtime, SessionRuntime::None)
                            {
                                Some(session_instance.session_id.clone())
                            } else {
                                None
                            }
                        })
                })
                .collect::<Vec<_>>();
            active_session_ids.sort();
            active_session_ids.dedup();
            inner.orchestrator_instances[instance_index].stop_in_progress = true;
            inner.orchestrator_instances[instance_index].active_session_ids_during_stop =
                Some(active_session_ids);
            inner.orchestrator_instances[instance_index]
                .stopped_session_ids_during_stop
                .clear();
            if let Err(err) = self.persist_internal_locked(&inner) {
                inner.orchestrator_instances[instance_index].stop_in_progress = false;
                inner.orchestrator_instances[instance_index].active_session_ids_during_stop = None;
                return Err(ApiError::internal(format!(
                    "failed to persist orchestrator stop state: {err:#}"
                )));
            }
            crate::prompt_queue::workflow_waits::begin(&mut inner, instance_index);
            Ok(())
        })();
        if let Err(err) = result {
            self.finish_orchestrator_stop(instance_id);
            return Err(err);
        }

        Ok(())
    }

    /// Finishes orchestrator stop.
    pub(crate) fn finish_orchestrator_stop(&self, instance_id: &str) {
        let releases = self.finish_workflow_waits(instance_id);
        self.stopping_orchestrator_ids
            .lock()
            .expect("orchestrator stop mutex poisoned")
            .remove(instance_id);
        self.stopping_orchestrator_session_ids
            .lock()
            .expect("orchestrator stop session mutex poisoned")
            .remove(instance_id);
        for release in releases {
            release.run(self);
        }
    }

    /// Records stopped orchestrator session.
    pub(crate) fn note_stopped_orchestrator_session(&self, instance_id: &str, session_id: &str) {
        self.stopping_orchestrator_session_ids
            .lock()
            .expect("orchestrator stop session mutex poisoned")
            .entry(instance_id.to_owned())
            .or_default()
            .insert(session_id.to_owned());
    }

    /// Returns the stopping orchestrator IDs snapshot.
    fn stopping_orchestrator_ids_snapshot(&self) -> HashSet<String> {
        self.stopping_orchestrator_ids
            .lock()
            .expect("orchestrator stop mutex poisoned")
            .clone()
    }

    /// Returns the stopping orchestrator session IDs snapshot.
    pub(crate) fn stopping_orchestrator_session_ids_snapshot(
        &self,
    ) -> HashMap<String, HashSet<String>> {
        self.stopping_orchestrator_session_ids
            .lock()
            .expect("orchestrator stop session mutex poisoned")
            .clone()
    }

    /// Prunes pending transitions for stopped orchestrator sessions.
    pub(crate) fn prune_pending_transitions_for_stopped_orchestrator_sessions(
        &self,
        instance_id: &str,
    ) -> Result<(), ApiError> {
        let mut stopping_sessions = self.stopping_orchestrator_session_ids_snapshot();
        let mut stopped_session_ids = stopping_sessions.remove(instance_id).unwrap_or_default();

        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let mut changed = false;
            if let Some(instance_index) = inner
                .orchestrator_instances
                .iter()
                .position(|instance| instance.id == instance_id)
            {
                let effective_stopped_session_ids = stopped_session_ids
                    .iter()
                    .cloned()
                    .chain(
                        inner.orchestrator_instances[instance_index]
                            .stopped_session_ids_during_stop
                            .iter()
                            .cloned(),
                    )
                    .collect::<HashSet<_>>();
                if inner.orchestrator_instances[instance_index].stop_in_progress {
                    inner.orchestrator_instances[instance_index].stop_in_progress = false;
                    changed = true;
                }
                if inner.orchestrator_instances[instance_index]
                    .active_session_ids_during_stop
                    .is_some()
                {
                    inner.orchestrator_instances[instance_index].active_session_ids_during_stop =
                        None;
                    changed = true;
                }
                if !inner.orchestrator_instances[instance_index]
                    .stopped_session_ids_during_stop
                    .is_empty()
                {
                    inner.orchestrator_instances[instance_index]
                        .stopped_session_ids_during_stop
                        .clear();
                    changed = true;
                }
                let dropped_pendings = inner.orchestrator_instances[instance_index]
                    .pending_transitions
                    .iter()
                    .filter(|pending| {
                        effective_stopped_session_ids.contains(&pending.destination_session_id)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !dropped_pendings.is_empty() {
                    for pending in &dropped_pendings {
                        acknowledge_pending_orchestrator_transition(
                            &mut inner,
                            instance_index,
                            pending,
                        );
                    }
                    changed = true;
                }
                stopped_session_ids = effective_stopped_session_ids;
            }

            let mut cleared_session_ids = Vec::new();
            for session_id in &stopped_session_ids {
                crate::prompt_queue::workflow_waits::withdrawn(&mut inner, instance_id, session_id);
                let Some(session_index) = inner.find_session_index(session_id) else {
                    continue;
                };
                // Read-only pre-check: skip the stamp bump on
                // sessions that have no orchestrator-sourced
                // prompts to clear. `session_mut_by_index` would
                // mark the session dirty via the mutation stamp
                // even if `clear_stopped_orchestrator_queued_prompts`
                // no-oped, forcing `collect_persist_delta` to
                // re-serialize the row for no real change. Route
                // through `session_by_index` (rather than the
                // direct `inner.sessions[…]` index) for
                // consistency with the sibling read-first
                // callers in `session/sync.rs`.
                let record = inner
                    .session_by_index(session_index)
                    .expect("session index should be valid");
                if !crate::prompt_queue::wait_delivery::has_workflow_prompt(record) {
                    continue;
                }
                if clear_stopped_orchestrator_queued_prompts(&mut inner, session_index) {
                    cleared_session_ids.push(session_id.clone());
                }
                // Retiring a refused wait also changes its session row.
                changed = true;
            }

            let boot_withdrawals = if changed {
                let (_, outcome) = match self.commit_locked_with_persist_outcome(&mut inner) {
                    Ok(res) => res,
                    Err(err) => {
                        crate::prompt_queue::wait_delivery::mark_staged_workflow_boot_withdrawals_failed_locked(
                            &mut inner,
                            &cleared_session_ids,
                        );
                        return Err(ApiError::internal(format!(
                            "failed to persist orchestrator stop cleanup: {err:#}"
                        )));
                    }
                };
                crate::prompt_queue::wait_delivery::finish_committed_workflow_boot_withdrawals_locked(
                    &mut inner,
                    &cleared_session_ids,
                    &outcome,
                )
            } else {
                Vec::new()
            };
            drop(inner);
            let guards: Vec<_> = boot_withdrawals
                .into_iter()
                .map(|w| w.into_guard(self))
                .collect();
            self.confirm_stop_withdrawal_batch(guards)?;
        }

        Ok(())
    }

    /// Returns whether session not running conflict.
    fn is_session_not_running_conflict(error: &ApiError) -> bool {
        error.status == StatusCode::CONFLICT
            && error.message == SESSION_NOT_RUNNING_CONFLICT_MESSAGE
    }

    /// Stops orchestrator instance.
    pub(crate) fn stop_orchestrator_instance(
        &self,
        instance_id: &str,
    ) -> Result<StateResponse, ApiError> {
        if let Some(target) = self.remote_orchestrator_target(instance_id)? {
            return self.proxy_remote_stop_orchestrator_instance(target);
        }
        self.begin_orchestrator_stop(instance_id)?;
        let mut resume_after_abort = false;
        let stop_result = (|| {
            let (session_ids, active_session_ids) = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                let instance_index = inner
                    .orchestrator_instances
                    .iter()
                    .position(|instance| instance.id == instance_id)
                    .ok_or_else(|| ApiError::not_found("orchestrator instance not found"))?;
                if inner.orchestrator_instances[instance_index].status
                    == OrchestratorInstanceStatus::Stopped
                {
                    return Err(ApiError::conflict("orchestrator is already stopped"));
                }

                let session_ids = inner.orchestrator_instances[instance_index]
                    .session_instances
                    .iter()
                    .map(|session| session.session_id.clone())
                    .collect::<Vec<_>>();
                let active_session_ids = session_ids
                    .iter()
                    .filter(|session_id| {
                        inner
                            .find_session_index(session_id)
                            .is_some_and(|session_index| {
                                let record = &inner.sessions[session_index];
                                matches!(
                                    record.session.status,
                                    SessionStatus::Active | SessionStatus::Approval
                                ) && !matches!(record.runtime, SessionRuntime::None)
                            })
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                (session_ids, active_session_ids)
            };
            resume_after_abort = true;

            let mut stop_error = None;
            for session_id in active_session_ids {
                match self.stop_session_with_options(
                    &session_id,
                    StopSessionOptions {
                        dispatch_queued_prompts_on_success: false,
                        pause_automatic_resumes_on_success: false,
                        orchestrator_stop_instance_id: Some(instance_id.to_owned()),
                    },
                ) {
                    Ok(_) => {}
                    Err(err) => {
                        if Self::is_session_not_running_conflict(&err) {
                            continue;
                        }
                        if stop_error.is_none() {
                            stop_error = Some(err);
                        }
                    }
                }
            }
            if let Some(err) = stop_error {
                return Err(err);
            }

            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let (revision, orchestrators, withdrawn, boot_withdrawals) = {
                let instance_index = inner
                    .orchestrator_instances
                    .iter()
                    .position(|instance| instance.id == instance_id)
                    .ok_or_else(|| ApiError::not_found("orchestrator instance not found"))?;
                if inner.orchestrator_instances[instance_index].status
                    == OrchestratorInstanceStatus::Stopped
                {
                    return Err(ApiError::conflict("orchestrator is already stopped"));
                }

                {
                    let instance = &mut inner.orchestrator_instances[instance_index];
                    instance.status = OrchestratorInstanceStatus::Stopped;
                    instance.pending_transitions.clear();
                    instance.error_message = None;
                    instance.completed_at = Some(stamp_orchestrator_template_now());
                    instance.stop_in_progress = false;
                    instance.active_session_ids_during_stop = None;
                    instance.stopped_session_ids_during_stop.clear();
                }
                let mut withdrawn = Vec::new();
                for session_id in &session_ids {
                    crate::prompt_queue::workflow_waits::withdrawn(
                        &mut inner,
                        instance_id,
                        session_id,
                    );
                    let Some(session_index) = inner.find_session_index(session_id) else {
                        continue;
                    };
                    if clear_stopped_orchestrator_queued_prompts(&mut inner, session_index) {
                        withdrawn.push(session_id.clone());
                    }
                }
                let (revision, outcome) = match self
                    .commit_persisted_delta_locked_with_outcome(&mut inner)
                {
                    Ok(res) => res,
                    Err(err) => {
                        crate::prompt_queue::wait_delivery::mark_staged_workflow_boot_withdrawals_failed_locked(
                                &mut inner,
                                &withdrawn,
                            );
                        return Err(ApiError::internal(format!(
                            "failed to persist orchestrator state: {err:#}"
                        )));
                    }
                };
                let boot_withdrawals =
                    crate::prompt_queue::wait_delivery::finish_committed_workflow_boot_withdrawals_locked(
                        &mut inner,
                        &withdrawn,
                        &outcome,
                    );
                (
                    revision,
                    inner.orchestrator_instances.clone(),
                    withdrawn,
                    boot_withdrawals,
                )
            };
            self.publish_orchestrators_updated(&inner, revision, orchestrators);
            self.publish_session_waits_for_sessions_locked(&inner, withdrawn);
            Ok((
                self.immutable_state_snapshot_locked(&inner),
                boot_withdrawals,
            ))
        })();
        let (stop_result, boot_guards) = match stop_result {
            Ok((snapshot, boot_withdrawals)) => {
                let guards: Vec<_> = boot_withdrawals
                    .into_iter()
                    .map(|w| w.into_guard(self))
                    .collect();
                (Ok(snapshot), guards)
            }
            Err(err) => (Err(err), Vec::new()),
        };
        if stop_result.is_err() && resume_after_abort {
            if let Err(err) =
                self.prune_pending_transitions_for_stopped_orchestrator_sessions(instance_id)
            {
                eprintln!(
                    "orchestrator stop warning> failed pruning pending transitions after aborted stop `{}`: {err:#?}",
                    instance_id
                );
            }
        }
        self.finish_orchestrator_stop(instance_id);
        if stop_result.is_err() && resume_after_abort {
            if let Err(err) = self.resume_pending_orchestrator_transitions() {
                eprintln!(
                    "orchestrator stop warning> failed resuming pending transitions after aborted stop `{}`: {err:#}",
                    instance_id
                );
            }
        }
        let withdrawal_confirm = self.confirm_stop_withdrawal_batch(boot_guards);
        let snapshot = stop_result?;
        withdrawal_confirm?;
        Ok(snapshot.materialize())
    }

    /// Whether the transition prompt `prompt_id` has left the destination's
    /// queue as a started turn: it is no longer queued and its message is in
    /// the session's transcript.
    fn orchestrator_prompt_was_started(&self, session_id: &str, prompt_id: &str) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .map(|index| &inner.sessions[index])
            .is_some_and(|record| {
                !record
                    .queued_prompts
                    .iter()
                    .any(|queued| queued.pending_prompt.id == prompt_id)
                    && record
                        .session
                        .messages
                        .iter()
                        .rev()
                        .any(|message| message.id() == prompt_id)
            })
    }

    /// Resumes pending orchestrator transitions.
    pub(crate) fn resume_pending_orchestrator_transitions(&self) -> Result<()> {
        #[cfg(test)]
        assert!(
            self.inner.is_not_held_by_current_thread_for_test(),
            "orchestrator transition dispatch must run after releasing the state lock"
        );
        let mut changed = false;
        loop {
            if !self.accept_next_pending_orchestrator_transition()? {
                break;
            }
            changed = true;
        }

        let stopping_orchestrator_ids = self.stopping_orchestrator_ids_snapshot();
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let delta = {
            let deadlocked =
                mark_deadlocked_orchestrator_instances(&mut inner, &stopping_orchestrator_ids);
            if deadlocked {
                self.commit_locked(&mut inner)?;
            }
            if changed || deadlocked {
                Some((inner.revision, inner.orchestrator_instances.clone()))
            } else {
                None
            }
        };
        if let Some((revision, orchestrators)) = delta {
            self.publish_orchestrators_updated(&inner, revision, orchestrators);
        }

        Ok(())
    }

    /// Accepts next pending orchestrator transition.
    fn accept_next_pending_orchestrator_transition(&self) -> Result<bool> {
        let stopping_orchestrator_ids = self.stopping_orchestrator_ids_snapshot();
        let dispatch_destination_session_id = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");

            let Some(action) = next_pending_transition_action(&inner, &stopping_orchestrator_ids)
            else {
                return Ok(false);
            };

            match action {
                PendingTransitionAction::Acknowledge {
                    instance_index,
                    pendings,
                } => {
                    for pending in &pendings {
                        acknowledge_pending_orchestrator_transition(
                            &mut inner,
                            instance_index,
                            pending,
                        );
                    }
                    self.commit_locked(&mut inner)?;
                    return Ok(true);
                }
                PendingTransitionAction::Deliver {
                    destination_session_id,
                    destination_template,
                    instance_index,
                    pendings,
                    rendered_prompt,
                } => {
                    let Some(destination_session_index) =
                        inner.find_session_index(&destination_session_id)
                    else {
                        for pending in &pendings {
                            acknowledge_pending_orchestrator_transition(
                                &mut inner,
                                instance_index,
                                pending,
                            );
                        }
                        self.commit_locked(&mut inner)?;
                        return Ok(true);
                    };

                    let final_prompt = build_orchestrator_destination_prompt(
                        &inner.sessions[destination_session_index],
                        destination_template
                            .as_ref()
                            .map(|template| template.instructions.as_str())
                            .unwrap_or(""),
                        &rendered_prompt,
                    );

                    if final_prompt.trim().is_empty() {
                        for pending in &pendings {
                            acknowledge_pending_orchestrator_transition(
                                &mut inner,
                                instance_index,
                                pending,
                            );
                        }
                        self.commit_locked(&mut inner)?;
                        return Ok(true);
                    }

                    let eligible_without_boot = !matches!(
                        inner.sessions[destination_session_index].session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    ) && inner.sessions[destination_session_index]
                        .queued_prompts
                        .is_empty()
                        && !record_has_archived_codex_thread(
                            &inner.sessions[destination_session_index],
                        )
                        // A destination whose next opening waits for a
                        // predecessor keeps the prompt queued; the release
                        // of that wait dispatches it.
                        && !engram_opening_waits_for_predecessor(
                            &inner.sessions[destination_session_index],
                        );
                    let boot_ready =
                        inner.boot_queue_predecessors_ready_for_session(&destination_session_id);
                    let should_dispatch_now = eligible_without_boot && boot_ready;
                    let message_id = inner.next_message_id();
                    let prompt_id = message_id.clone();
                    queue_orchestrator_prompt_on_record(
                        inner
                            .session_mut_by_index(destination_session_index)
                            .expect("session index should be valid"),
                        PendingPrompt {
                            engram_interrupted: false,
                            is_engram_retained: false,
                            attachments: Vec::new(),
                            id: message_id,
                            timestamp: stamp_now(),
                            text: final_prompt,
                            expanded_text: None,
                            source: None,
                        },
                        Vec::new(),
                    );
                    if eligible_without_boot && !boot_ready {
                        // Preserve wake eligibility for live-runtime destinations
                        // whose boot mailbox recovery is still held; cold
                        // sessions are also deduplicated against
                        // `dispatch_orphaned_workflow_prompt_for_session`.
                        crate::turn::record_boot_deferred_ordinary_wake_locked(
                            &mut inner,
                            destination_session_index,
                            true,
                            false,
                        );
                    }
                    for pending in &pendings {
                        acknowledge_pending_orchestrator_transition(
                            &mut inner,
                            instance_index,
                            pending,
                        );
                    }
                    self.commit_locked(&mut inner)?;

                    should_dispatch_now.then(|| (destination_session_id, prompt_id))
                }
            }
        };

        if let Some((destination_session_id, prompt_id)) = dispatch_destination_session_id {
            #[cfg(test)]
            self.runtime_observation_lifetime
                .observe("orchestrator_transition_accepted");
            let Some(dispatch) = self.dispatch_next_queued_turn(&destination_session_id, false)?
            else {
                // The prompt was saved and the state lock released before
                // this dispatch. Another drain of the destination's queue,
                // such as the end of a wait for its closing read, may have
                // started that very prompt in between: the transition has
                // started, and the pass goes on.
                if self.orchestrator_prompt_was_started(&destination_session_id, &prompt_id) {
                    return Ok(true);
                }
                return Err(anyhow!(
                    "queued orchestrator transition prompt disappeared before dispatch"
                ));
            };
            if let Err(err) = deliver_turn_dispatch(self, dispatch)
                .into_background_result("orchestrator lifecycle")
            {
                eprintln!(
                    "orchestrator transition warning> failed to dispatch queued prompt for session `{}`: {}",
                    destination_session_id, err.message
                );
            }
        }

        Ok(true)
    }
}
