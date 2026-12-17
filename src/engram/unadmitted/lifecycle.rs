use crate::acceptance::evaluation_closing_checkpoint;
use crate::claude::{ClaudeWorkOrigin, EngramObservationProvenance};
use crate::engram::check::EngramCheckCommand;
use crate::engram::declared_tests::EngramDeclaredBinding;
use crate::engram::host_adapter::engram_source_root_base_is_enabled_locked;
use crate::engram::host_adapter::{EngramExecutionOutcome, engram_project_for_session_locked};
use crate::engram::named_root::{
    EngramRootCapture, engram_root_capture_locked, engram_turn_root_capture_locked,
};
use crate::engram::source::{
    EngramObservedTurnOutcome, EngramTurnSourceRoot, engram_work_source_root_for_claim,
    settle_engram_named_predecessor_locked,
};
use crate::engram::turn_checks::EngramRecorderObservation;
use crate::engram::turn_checks::EngramWriterAct;
use crate::engram::turn_checks::engram_carry_running_codex_checks;
use crate::engram::turn_checks::engram_reconcile_claude_consumer;
use crate::engram::turn_checks::{
    engram_close_unended_checks, engram_mark_checks_overlapped_by, engram_publish_check_notice,
};
use crate::engram::unadmitted::capture::{
    EngramRuntimeClosingJob, EngramRuntimeClosingScope, EngramRuntimeObservedTurn,
    EngramRuntimeOpeningRoot,
};
use crate::engram::unadmitted::closing::{
    EngramClosingFocusHold, engram_session_named_another_root,
};
use crate::file_event_attribution::freeze_active_turn_file_change_scope;
use crate::messages::{push_message_on_record, session_message_count};
use crate::prompt_queue::{
    PromptDeliveryOutcome, apply_prompt_delivery_outcome, session_resource_reset_in_progress,
};
use crate::session::{RuntimeToken, SessionRuntime};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::test_run::clear_finished_unclassified_test_commands_locked;
use crate::turns::stamp_now;
use crate::wire::{Author, Message, SessionStatus};
use anyhow::Result;
use std::path::PathBuf;

mod registered_check_notices;
pub(crate) use registered_check_notices::*;
mod registered_closing_baseline;
pub(crate) use registered_closing_baseline::*;
mod received_check_notice;
pub(crate) use received_check_notice::*;

// Shared observation lifecycle after the existing runtime/turn ownership fence.
// Ordinary host-started turns and adopted runtime-started turns use the same
// immutable report owner; foreign and replaced frames never enter its trace.

pub(crate) fn ordinary_runtime_observation_enabled(inner: &StateInner, session_id: &str) -> bool {
    engram_source_root_base_is_enabled_locked(inner, session_id)
        && engram_project_for_session_locked(inner, session_id)
            .and_then(|project| project.engram.as_ref())
            .is_some_and(|settings| settings.execution_observability)
}

pub(crate) fn runtime_observation_opening_root(
    inner: &StateInner,
    session_id: &str,
) -> Option<EngramRuntimeOpeningRoot> {
    let index = inner.find_session_index(session_id)?;
    let binding = inner.sessions[index].engram.work_binding.clone()?;
    let store = engram_project_for_session_locked(inner, session_id)?
        .engram
        .as_ref()?
        .authority_store_key
        .clone()?;
    let source_root = engram_work_source_root_for_claim(
        &inner.engram_work_source_roots,
        &store,
        &binding.work_id,
        &binding.claim_id,
    )
    .map(EngramTurnSourceRoot::from_entry);
    Some(EngramRuntimeOpeningRoot {
        provenance: engram_root_capture_locked(inner, session_id),
        store,
        binding,
        source_root,
    })
}

pub(crate) fn runtime_observation_check_owner(record: &SessionRecord) -> Option<&str> {
    let trace = record
        .engram
        .unadmitted_active_turn
        .as_ref()
        .filter(|trace| trace.generation == record.active_turn_generation)?;
    let opening = trace.opening_root.as_ref()?;
    (record.engram.work_binding.as_ref() == Some(&opening.binding))
        .then_some(trace.host_turn_ref.as_str())
}

pub(crate) fn start_ordinary_runtime_observation(inner: &mut StateInner, index: usize) {
    let session_id = inner.sessions[index].session.id.clone();
    if !ordinary_runtime_observation_enabled(inner, &session_id) {
        return;
    }
    let verified_store = engram_project_for_session_locked(inner, &session_id)
        .and_then(|project| project.engram.as_ref())
        .is_some_and(|settings| settings.authority_store_key.is_some());
    if !verified_store && inner.sessions[index].engram.work_binding.is_none() {
        // No verified store and no attributed claim can own a report. Do not
        // turn a normal chat in an unverified project into failure custody.
        return;
    }
    let opening_root = runtime_observation_opening_root(inner, &session_id);
    let opening_scope = EngramRuntimeClosingScope::capture(inner, &session_id).ok();
    let record = &mut inner.sessions[index];
    // A repeated start cannot replace the same trace, and an unfinished
    // predecessor remains owned by its terminal/recovery path rather than
    // silently losing its observed facts to a successor.
    if record.engram.unadmitted_active_turn.is_some() {
        return;
    }
    let Some(prompt) = record
        .provider_handoff_observations
        .prepared
        .as_ref()
        .filter(|prompt| prompt.turn_generation == record.active_turn_generation)
    else {
        return;
    };
    record.engram.unadmitted_active_turn = Some(EngramRuntimeObservedTurn::started(
        prompt.prompt_id.clone(),
        record.active_turn_generation,
    ));
    let watch_root = opening_root
        .as_ref()
        .and_then(|opening| opening.source_root.as_ref())
        .map(|source| PathBuf::from(&source.root));
    record
        .engram
        .unadmitted_active_turn
        .as_mut()
        .expect("installed trace")
        .opening_root = opening_root;
    record
        .engram
        .unadmitted_active_turn
        .as_mut()
        .expect("installed trace")
        .opening_scope = opening_scope;
    if record.claude_outstanding.any() {
        mark_runtime_observation_source_uncertain(record);
    }
    if let Some(root) = watch_root {
        inner.note_workspace_watch_root(&root);
    }
}

pub(crate) fn mark_runtime_observation_source_uncertain(record: &mut SessionRecord) -> bool {
    let generation = record.active_turn_generation;
    let Some(trace) = record
        .engram
        .unadmitted_active_turn
        .as_mut()
        .filter(|trace| trace.generation == generation)
    else {
        return false;
    };
    if trace.source_attribution_uncertain {
        return false;
    }
    trace.source_attribution_uncertain = true;
    true
}

pub(crate) fn adopt_runtime_observation(
    record: &mut SessionRecord,
    notice_message_id: &str,
    generation: u64,
    opening_root: Option<EngramRuntimeOpeningRoot>,
) {
    if record.engram.unadmitted_active_turn.is_some() {
        return;
    }
    record.engram.unadmitted_active_turn = Some(EngramRuntimeObservedTurn::adopted(
        notice_message_id.to_owned(),
        generation,
    ));
    record
        .engram
        .unadmitted_active_turn
        .as_mut()
        .expect("installed trace")
        .opening_root = opening_root;
}

pub(crate) fn observe_runtime_unadmitted_command(
    record: &mut SessionRecord,
    provenance: &EngramObservationProvenance,
    observation: &EngramRecorderObservation<'_>,
) {
    observe_runtime_unadmitted_recognized_command(record, provenance, observation, None, None);
}

pub(crate) fn runtime_unadmitted_trace<'a>(
    record: &'a SessionRecord,
    provenance: &EngramObservationProvenance,
) -> Option<&'a EngramRuntimeObservedTurn> {
    let trace = record.engram.unadmitted_active_turn.as_ref()?;
    if record.active_turn_generation != trace.generation {
        return None;
    }
    match provenance {
        EngramObservationProvenance::Runtime {
            token,
            turn_generation,
        } => {
            if !record.runtime.matches_runtime_token(token) || *turn_generation != trace.generation
            {
                return None;
            }
        }
        // ACP readers carry explicit runtime/turn ownership. Ambient events
        // remain available to the separately fenced Codex adapter only.
        EngramObservationProvenance::Ambient => {
            if !matches!(record.runtime, SessionRuntime::Codex(_)) {
                return None;
            }
        }
        EngramObservationProvenance::Claude(provenance) => {
            if !record.runtime.matches_runtime_token(&provenance.token) {
                return None;
            }
            match provenance.origin {
                ClaudeWorkOrigin::Attempt { turn_generation }
                    if turn_generation == trace.generation => {}
                ClaudeWorkOrigin::Adopted { turn_generation }
                    if turn_generation == trace.generation
                        && record.adopted_claude_turn_generation == Some(trace.generation) => {}
                _ => return None,
            }
        }
    }
    Some(trace)
}

pub(crate) fn observe_runtime_unadmitted_recognized_command(
    record: &mut SessionRecord,
    provenance: &EngramObservationProvenance,
    observation: &EngramRecorderObservation<'_>,
    recognized: Option<&EngramCheckCommand>,
    declared: Option<&EngramDeclaredBinding>,
) {
    if runtime_unadmitted_trace(record, provenance).is_none() {
        return;
    }
    let fresh_start = matches!(observation, EngramRecorderObservation::CommandStarted { key, .. }
        if !record.engram.running_command_keys.contains_key(*key));
    if let Some(trace) = record.engram.unadmitted_active_turn.as_mut() {
        trace.observe_recognized(observation, recognized, declared, fresh_start);
    }
}

pub(crate) fn observe_runtime_unadmitted_declared_end(
    record: &mut SessionRecord,
    provenance: &EngramObservationProvenance,
    observation: &EngramRecorderObservation<'_>,
    expected_turn: &str,
    expected_check: &str,
    binding: &EngramDeclaredBinding,
    outcome: Option<EngramExecutionOutcome>,
) {
    observe_runtime_unadmitted_captured_end(
        record,
        provenance,
        observation,
        expected_turn,
        expected_check,
        Some(binding),
        outcome,
    );
}

pub(crate) fn observe_runtime_unadmitted_captured_end(
    record: &mut SessionRecord,
    provenance: &EngramObservationProvenance,
    observation: &EngramRecorderObservation<'_>,
    expected_turn: &str,
    expected_check: &str,
    binding: Option<&EngramDeclaredBinding>,
    outcome: Option<EngramExecutionOutcome>,
) {
    let EngramRecorderObservation::CommandFinished { key, .. } = observation else {
        return;
    };
    if runtime_unadmitted_trace(record, provenance).is_none_or(|trace| {
        trace.host_turn_ref != expected_turn
            || trace
                .commands
                .iter()
                .rev()
                .find(|entry| entry.tool_key == *key)
                .is_none_or(|entry| entry.check.host_check_id != expected_check)
    }) {
        return;
    }
    if let Some(trace) = record.engram.unadmitted_active_turn.as_mut() {
        trace.observe_with_facts(observation, None, binding, outcome, false);
    }
}

impl AppState {
    // Provider handoff uses only the opening captured at turn start. Remote
    // confirmation belongs to the observation owner, never a runtime reader.
    pub(crate) fn prepare_ordinary_opening_root_before_handoff(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        generation: u64,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        let record = &inner.sessions[index];
        if !record.runtime.matches_runtime_token(token)
            || record.active_turn_generation != generation
            || record.session.status != SessionStatus::Active
            || record.runtime_stop_in_progress
            || record.engram.observation_delete_requested
            || session_resource_reset_in_progress(&inner, record)
            || !ordinary_runtime_observation_enabled(&inner, session_id)
            || record.engram.work_binding.is_none()
        {
            return;
        }
        if !record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .is_some_and(|trace| {
                trace.generation == generation
                    && trace.commands.is_empty()
                    && !trace.opening_prepared
                    && record
                        .provider_handoff_observations
                        .prepared
                        .as_ref()
                        .is_some_and(|prompt| {
                            prompt.turn_generation == generation
                                && prompt.prompt_id == trace.notice_message_id
                        })
            })
        {
            return;
        }
        inner.sessions[index]
            .engram
            .unadmitted_active_turn
            .as_mut()
            .expect("checked trace")
            .opening_prepared = true;
        if engram_turn_root_capture_locked(&inner, session_id) == EngramRootCapture::Unconfirmed {
            mark_runtime_observation_source_uncertain(&mut inner.sessions[index]);
        }
        // Turn-start's first sweep preceded installation of the captured root.
        engram_mark_checks_overlapped_by(&mut inner, index, EngramWriterAct::Presence);
    }

    // Called only past a terminal path's runtime/generation/stop-owner fence,
    // before it clears those markers. Facts and the job share that path's
    // persistence commit; no RPC or source measurement occurs here.
    pub(crate) fn queue_runtime_observation_close_with_notices_locked(
        &self,
        inner: &mut StateInner,
        index: usize,
        outcome: EngramObservedTurnOutcome,
        registered: &[RegisteredCheckNotice],
    ) {
        if inner.sessions[index]
            .engram
            .observed_source_root()
            .is_some()
        {
            inner.invalidate_workspace_watch_roots();
        }
        let record = &mut inner.sessions[index];
        if record.discard_unsent_named_root_observation() {
            // A Stop or another terminal owner can win before the enqueue
            // lock. This exact prepared prompt never reached the provider.
            let generation = record.active_turn_generation;
            apply_prompt_delivery_outcome(
                record,
                generation,
                PromptDeliveryOutcome::Rejected(
                    "the named-root continuation ended before provider enqueue".to_owned(),
                ),
            );
            record.provider_handoff_observations.prepared = None;
            return;
        }
        // Retained work can become hazardous without a fresh frame callback.
        // Freeze the source-attribution decision under this same close lock.
        engram_reconcile_claude_consumer(inner, index);
        let closed_session_id = inner.sessions[index].session.id.clone();
        let closed_turn_generation = inner.sessions[index].active_turn_generation;
        clear_finished_unclassified_test_commands_locked(
            inner,
            &closed_session_id,
            closed_turn_generation,
            true,
        );
        let record = &inner.sessions[index];
        let Some(mut trace) = record.engram.unadmitted_active_turn.as_ref().cloned() else {
            return;
        };
        if trace.generation != record.active_turn_generation {
            // This terminal path owns the current runtime/generation, so it
            // cannot close the predecessor as though it were this turn.
            // Preserve its facts without a fabricated measurement or report,
            // and release stale custody so the next opening can be observed.
            inner.sessions[index].engram.unadmitted_active_turn = None;
            let message = Message::Text {
                attachments: Vec::new(),
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                author: Author::System,
                text: format!(
                    "Retained observation {} belongs to an earlier turn and was not captured at this turn's end. Its facts are preserved in this notice without new credit. The next ordinary turn can capture the current source root.",
                    trace.host_turn_ref
                ),
                expanded_text: Some(
                    serde_json::to_string_pretty(&trace).unwrap_or_else(|_| format!("{trace:#?}")),
                ),
                source: None,
            };
            push_message_on_record(&mut inner.sessions[index], message);
            settle_engram_named_predecessor_locked(
                inner,
                index,
                Some("the predecessor generation no longer owns this close"),
            );
            return;
        }
        let session_id = record.session.id.clone();
        freeze_active_turn_file_change_scope(&mut inner.sessions[index]);
        trace.observed_outcome = Some(outcome);
        // Consume both endpoints. An evaluation-request measurement can
        // compare only its own turn's first close, never bridge later gaps.
        // Only a later recorded closing sighting supplies a successor's
        // ordinary checkpoint; an existing ordinary comparison keeps priority.
        let baseline = inner.sessions[index].engram.runtime_checkpoint.take();
        let evaluation = inner.sessions[index].engram.evaluation_checkpoint.take();
        let scope = EngramRuntimeClosingScope::capture(inner, &session_id).map(|mut terminal| {
            // Only this exact acknowledged name-B transition retains A's
            // opening image. Ordinary closes and explicit constructor callers
            // keep their terminal scope, including same-claim root changes.
            let record = &inner.sessions[index];
            let opening = trace.opening_scope.as_ref();
            if let Some(opening) = opening
                && opening
                    .connection
                    .same_observation_authority(&terminal.connection)
            {
                terminal
                    .connection
                    .actor_context
                    .clone_from(&opening.connection.actor_context);
            }
            let pending = record.engram.pending_naming_selection.as_ref();
            match (opening, pending) {
                (Some(opening), Some(selection))
                    if selection.applied_in_generation.is_none()
                        && selection.previous.is_some()
                        && selection.named_turn_ref.as_deref()
                            == Some(trace.host_turn_ref.as_str())
                        && selection.previous.as_ref() == opening.binding.as_ref()
                        && selection.previous.as_ref() != Some(&selection.binding)
                        && terminal.binding == opening.binding
                        && terminal.store == opening.store
                        && terminal.connection == opening.connection
                        && terminal.workdir == opening.workdir
                        && selection.store == opening.store
                        && selection
                            .connection
                            .same_observation_authority(&opening.connection)
                        && record.engram.named_root == selection.previous_root =>
                {
                    opening.clone()
                }
                _ => terminal,
            }
        });
        let baseline = baseline.or_else(|| {
            scope
                .as_ref()
                .ok()
                .and_then(|scope| evaluation_closing_checkpoint(evaluation.as_ref(), &trace, scope))
        });
        let check_baselines = scope
            .as_ref()
            .ok()
            .map(|scope| registered_closing_baselines_locked(inner, index, registered, scope))
            .unwrap_or_default();
        let focus_may_have_moved = scope
            .as_ref()
            .is_ok_and(|scope| engram_session_named_another_root(inner, &session_id, scope));
        let (mut notices, correlated) = registered_check_notices_locked(inner, index, registered);
        let record = &mut inner.sessions[index];
        notices.extend(engram_carry_running_codex_checks(
            record,
            &trace.host_turn_ref,
            trace.generation,
        ));
        record.engram.active_turn_checks.retain(|check| {
            !correlated
                .iter()
                .any(|(turn, sequence)| turn == &check.host_turn_ref && *sequence == check.sequence)
        });
        notices.extend(engram_close_unended_checks(
            &mut record.engram,
            Some(&trace.host_turn_ref),
            "the ordinary turn's end",
        ));
        record
            .engram
            .active_turn_checks
            .retain(|check| check.end.is_some());
        for notice in notices {
            engram_publish_check_notice(
                &session_id,
                &mut record.engram,
                notice,
                &mut std::io::stderr(),
            );
        }
        record.engram.unadmitted_active_turn = None;
        record.engram.runtime_closed_turn_ref = Some(trace.host_turn_ref.clone());
        // Only the checks accepted by this terminal's correlation fences may
        // later upgrade their exact published fragments. The observer can
        // start now, but its publication waits for this state lock to release.
        let received = registered
            .iter()
            .filter(|notice| {
                correlated.iter().any(|(turn, sequence)| {
                    turn == &notice.check.host_turn_ref && *sequence == notice.check.sequence
                })
            })
            .cloned()
            .collect();
        self.schedule_received_launcher_notices(received);
        match scope {
            Ok(scope) => {
                if !record
                    .engram
                    .unadmitted_closing_jobs
                    .iter()
                    .any(|job| job.trace.host_turn_ref == trace.host_turn_ref)
                    && !record
                        .engram
                        .unadmitted_reports
                        .iter()
                        .any(|report| report.host_turn_ref == trace.host_turn_ref)
                {
                    let mut job = EngramRuntimeClosingJob::new(trace, baseline, scope);
                    job.registered_check_baselines = check_baselines;
                    if focus_may_have_moved
                        && !self
                            .runtime_observation_lifetime
                            .stopping
                            .load(std::sync::atomic::Ordering::Acquire)
                    {
                        // A prompt already waiting opens only after this
                        // job's closing read has decided the focused item.
                        // A retired worker lifetime reads no focus, so
                        // nothing waits for it.
                        record.engram.closing_focus_hold =
                            Some(EngramClosingFocusHold::of(&job.trace.host_turn_ref));
                    }
                    record.engram.unadmitted_closing_jobs.push(job);
                }
                // The kick waits for this lock to be released. Delivery still
                // requires exact SQLite row read-back, even if commit fails.
                let state = self.clone();
                if let Err(error) = self
                    .capture_lifetime
                    .spawn_observer("termal-observation-kick", move || {
                        state.start_runtime_observation_worker(&session_id)
                    })
                {
                    eprintln!("engram> observation worker kick failed: {error}");
                    // No worker will read the focus: nothing may wait for it.
                    record.engram.closing_focus_hold = None;
                }
            }
            Err(reason) => {
                let message = Message::Text {
                    attachments: Vec::new(),
                    id: inner.next_message_id(),
                    timestamp: stamp_now(),
                    author: Author::System,
                    text: format!(
                        "Runtime-started turn not reported to Engram: {reason}. Its checks remain uncredited."
                    ),
                    expanded_text: Some(
                        serde_json::to_string_pretty(&trace)
                            .unwrap_or_else(|_| format!("{trace:#?}")),
                    ),
                    source: None,
                };
                push_message_on_record(&mut inner.sessions[index], message);
                settle_engram_named_predecessor_locked(
                    inner,
                    index,
                    Some("closing scope could not be captured"),
                );
            }
        }
    }

    pub(crate) fn close_runtime_observation_logged(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        adopted_generation: Option<u64>,
        outcome: EngramObservedTurnOutcome,
    ) {
        if let Err(error) =
            self.close_runtime_observation(session_id, token, adopted_generation, outcome)
        {
            eprintln!(
                "engram> runtime observation for {session_id} could not be queued: {error:#}"
            );
        }
    }

    pub(crate) fn close_runtime_observation(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        adopted_generation: Option<u64>,
        outcome: EngramObservedTurnOutcome,
    ) -> Result<()> {
        let Some(_install) = self.runtime_observation_lifetime.enter("close") else {
            return Ok(());
        };
        let registered = self.prepare_registered_check_notices(session_id);
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(());
        };
        let record = &inner.sessions[index];
        if !record.runtime.matches_runtime_token(token)
            || record.runtime_stop_in_progress
            || record.adopted_claude_turn_generation != adopted_generation
            || adopted_generation != Some(record.active_turn_generation)
        {
            return Ok(());
        }
        let messages_before = session_message_count(&inner.sessions[index]);
        self.queue_runtime_observation_close_with_notices_locked(
            &mut inner,
            index,
            outcome,
            &registered,
        );
        inner.stamp_session_at_index(index);
        if session_message_count(&inner.sessions[index]) != messages_before {
            self.commit_session_locked(&mut inner, session_id)?;
        } else {
            self.persist_session_internal_locked(&inner, session_id)?;
        }
        Ok(())
    }
}
