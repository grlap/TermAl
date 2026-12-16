// Terminal callbacks can dispatch a queued turn, whose reset detaches from the
// same shared map. Carry owned work across an explicit map-guard release.

use crate::codex::reviewer_mcp_lifecycle::defer_codex_reviewer_mcp_finish;
use crate::codex::turn_cleanup::schedule_shared_codex_completed_turn_cleanup;
use crate::prompt_queue::PromptDeliveryOutcome;
use crate::prompt_queue::TurnFailureKind;
use crate::runtime::{
    SharedCodexCompletedTurnCleanup, SharedCodexSessionMap, SharedCodexSessionState,
};
use crate::session::RuntimeToken;
use crate::state::AppState;
use crate::test_run::TEST_RUN_REGISTRATION_DURABILITY_BUDGET;
use anyhow::Result;
use serde_json::Value;
use std::sync::Arc;
#[derive(Clone)]
pub(crate) struct SharedCodexTerminalIdentity {
    pub(crate) session_id: String,
    pub(crate) runtime: RuntimeToken,
    pub(crate) generation: u64,
    shared_generation: Option<u64>,
    pub(crate) thread_id: Option<String>,
    pub(crate) attachment: Arc<()>,
}

impl SharedCodexTerminalIdentity {
    pub(crate) fn capture(
        state: &AppState,
        session_id: &str,
        runtime: &RuntimeToken,
        shared: &SharedCodexSessionState,
    ) -> Option<Self> {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let record = &inner.sessions[inner.find_session_index(session_id)?];
        if !record.runtime.matches_runtime_token(runtime)
            || shared
                .active_turn_generation
                .is_some_and(|g| g != record.active_turn_generation)
        {
            return None;
        }
        Some(Self {
            session_id: session_id.to_owned(),
            runtime: runtime.clone(),
            generation: record.active_turn_generation,
            shared_generation: shared.active_turn_generation,
            thread_id: shared.thread_id.clone(),
            attachment: shared.attachment.clone(),
        })
    }

    pub(crate) fn matches_attachment(&self, shared: &SharedCodexSessionState) -> bool {
        Arc::ptr_eq(&self.attachment, &shared.attachment)
            && self.shared_generation == shared.active_turn_generation
            && self.thread_id == shared.thread_id
    }

    pub(crate) fn is_current(&self, state: &AppState) -> bool {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(&self.session_id)
            .is_some_and(|index| {
                let record = &inner.sessions[index];
                record.runtime.matches_runtime_token(&self.runtime)
                    && record.active_turn_generation == self.generation
            })
    }
}

pub(crate) enum SharedCodexTerminalOutcome {
    Completed {
        turn_id: Option<String>,
    },
    Failed {
        error: Value,
        usage_limit_refusal: bool,
        detail: String,
        confirmed_terminal: bool,
        accept_delivery: bool,
        compacted: bool,
    },
}

pub(crate) struct SharedCodexTerminalEffect {
    pub(crate) owner: SharedCodexTerminalIdentity,
    pub(crate) outcome: SharedCodexTerminalOutcome,
}

impl SharedCodexTerminalEffect {
    /// No caller may retain the sessions guard here. Preparation is short and
    /// cannot dispatch; lifecycle effects below can detach and replace entries.
    pub(crate) fn apply(self, state: &AppState, sessions: &SharedCodexSessionMap) -> Result<()> {
        let Self { owner, outcome } = self;
        let (capacity, deferred) = {
            let mut shared = sessions
                .lock()
                .expect("shared Codex session mutex poisoned");
            let Some(session) = shared
                .get_mut(&owner.session_id)
                .filter(|session| owner.matches_attachment(session) && owner.is_current(state))
            else {
                return Ok(());
            };
            // The provider's typed quota terminal is independent of the
            // reviewer's later MCP settlement. A duplicate finish owns nothing.
            if let SharedCodexTerminalOutcome::Failed {
                usage_limit_refusal,
                error,
                ..
            } = &outcome
            {
                // The typed code is a string, or an object keyed by the code.
                let code = match error.get("codexErrorInfo") {
                    Some(Value::String(code)) => Some(code.as_str()),
                    Some(Value::Object(detail)) => detail.keys().next().map(String::as_str),
                    _ => None,
                };
                if let Some(code) = code {
                    // A current runtime's Unauthorized hints that the managed
                    // account needs a new /login. It never gates admission.
                    if code == "unauthorized" {
                        state.codex_account.note_managed_unauthorized();
                    }
                    state.note_turn_failure_kind(
                        &owner.session_id,
                        &owner.runtime,
                        owner.generation,
                        TurnFailureKind::from_codex_error_info(code),
                    );
                }
                if *usage_limit_refusal
                    && !session
                        .reviewer_mcp_gate
                        .as_deref()
                        .is_some_and(|gate| gate.starts_with("finish:"))
                {
                    state.note_evaluator_usage_limit(
                        &owner.session_id,
                        &owner.runtime,
                        owner.generation,
                    );
                }
            }
            // The native terminal closes the producer turn. Its final command
            // frame may still arrive during startup/registration, even after
            // transcript cleanup or successor dispatch. Schedule the outstanding
            // execution IDs only, using the existing cleanup worker.
            let mut outputs: Vec<_> = session
                .turn_state
                .launcher_output
                .values()
                .filter_map(|capture| capture.launch_execution())
                .filter(|(_, _, generation)| *generation == owner.generation)
                .map(|(execution, _, _)| execution.to_owned())
                .collect();
            // A tagged start can still be waiting for the original RPC. Its
            // exact execution, once proven, has this same late-output deadline.
            outputs.extend(
                session
                    .launch_calls
                    .pending
                    .lock()
                    .expect("Codex launch queue poisoned")
                    .queued_execution_ids(),
            );
            outputs.sort_unstable();
            outputs.dedup();
            if !outputs.is_empty() {
                let _ = sessions.cleanup_tx.send(SharedCodexCompletedTurnCleanup {
                    launcher_outputs: Some((state.clone(), outputs)),
                    window_pin: None,
                    owner: owner.clone(),
                    completed_turn_id: session.completed_turn_id.clone().unwrap_or_default(),
                    due_at: std::time::Instant::now() + TEST_RUN_REGISTRATION_DURABILITY_BUDGET,
                });
            }
            let capacity = match &outcome {
                SharedCodexTerminalOutcome::Completed { .. } => None,
                SharedCodexTerminalOutcome::Failed {
                    error,
                    confirmed_terminal,
                    compacted,
                    ..
                } => state.prepare_provider_capacity_failure(
                    &owner.session_id,
                    &owner.runtime,
                    Some(owner.generation),
                    *confirmed_terminal,
                    error,
                    *compacted,
                ),
            };
            if capacity.is_none() && matches!(&outcome, SharedCodexTerminalOutcome::Failed { .. }) {
                state.cancel_provider_capacity_retry_if_runtime_and_generation_match(
                    &owner.session_id,
                    &owner.runtime,
                    owner.generation,
                );
            }
            if matches!(
                &outcome,
                SharedCodexTerminalOutcome::Failed {
                    accept_delivery: true,
                    ..
                }
            ) {
                state.settle_prompt_delivery_of_runtime_turn(
                    &owner.session_id,
                    &owner.runtime,
                    Some(owner.generation),
                    PromptDeliveryOutcome::Accepted,
                );
            }
            let detail = match &outcome {
                SharedCodexTerminalOutcome::Completed { .. } => None,
                SharedCodexTerminalOutcome::Failed { detail, .. } => Some(detail.clone()),
            };
            let deferred = defer_codex_reviewer_mcp_finish(
                state,
                sessions,
                &owner.session_id,
                &owner.runtime,
                owner.thread_id.as_deref(),
                owner.generation,
                &mut session.reviewer_mcp_gate,
                detail,
            );
            if !deferred && matches!(&outcome, SharedCodexTerminalOutcome::Completed { .. }) {
                state.cancel_provider_capacity_retry_if_runtime_and_generation_match(
                    &owner.session_id,
                    &owner.runtime,
                    owner.generation,
                );
            }
            (capacity, deferred)
        };
        match outcome {
            SharedCodexTerminalOutcome::Completed { turn_id } => {
                // Pin the session's resident window before transitioning to
                // Idle so late `item/completed` or `item/agentMessage/delta`
                // updates during Codex's completed-turn grace period always
                // find the streamed message in memory. Dropping the cleanup
                // entry releases the pin and wakes one persistence recheck.
                let completed_turn_window_pin = turn_id
                    .as_ref()
                    .map(|_| Arc::new(state.pin_cold_session_window_owned(&owner.session_id)));
                if !deferred {
                    state.finish_turn_ok_if_runtime_and_generation_match(
                        &owner.session_id,
                        &owner.runtime,
                        owner.generation,
                    )?;
                }
                if let Some(turn_id) = turn_id {
                    schedule_shared_codex_completed_turn_cleanup(
                        sessions,
                        owner,
                        &turn_id,
                        completed_turn_window_pin,
                    );
                }
            }
            SharedCodexTerminalOutcome::Failed { detail, .. } => {
                if !deferred {
                    state.fail_turn_if_runtime_matches_and_report(
                        &owner.session_id,
                        &owner.runtime,
                        Some(owner.generation),
                        &detail,
                    )?;
                    if let Some(nonce) = capacity {
                        state.finish_provider_capacity_failure(&owner.session_id, &nonce)?;
                    }
                }
            }
        }
        Ok(())
    }
}
