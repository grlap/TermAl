// Starting a delegation child's turn: the check that the delegation may still
// start, the dispatch of the child's first turn, and the failure recorded
// when that dispatch fails. Does not own creating the delegation (create.rs)
// or the terminal marking itself (lifecycle.rs). New file, split from
// delegations.rs.

use crate::api::{TurnDispatchDeliveryOutcome, deliver_turn_dispatch};
use crate::delegations::DELEGATION_NO_LONGER_STARTABLE_MESSAGE;
#[cfg(test)]
use crate::delegations::TEST_FORCE_DELEGATION_START_FAILURE_PROMPT;
use crate::delegations::lifecycle::{
    delegation_is_terminal, detach_delegation_child_runtime_locked, mark_delegation_failed_locked,
};
use crate::delegations::waits::refresh_delegation_waits_locked;
use crate::runtime::DispatchTurnResult;
use crate::session_runtime::shutdown_removed_runtime;
use crate::state::AppState;
use crate::wire::{ApiError, SendMessageRequest};
use anyhow::Result;

impl AppState {
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn mark_delegation_failed_after_start_error(
        &self,
        delegation_id: &str,
        child_session_id: &str,
        detail: &str,
    ) -> Result<(), ApiError> {
        let (revision, _lifecycle_delta, detached_child, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_delegation_index(delegation_id)
                .ok_or_else(|| ApiError::not_found("delegation not found"))?;
            let Some(lifecycle_delta) = mark_delegation_failed_locked(&mut inner, index, detail)
            else {
                return Ok(());
            };
            let detached_child =
                detach_delegation_child_runtime_locked(&mut inner, child_session_id, None);
            let wait_refresh = refresh_delegation_waits_locked(&mut inner);
            let revision = self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!("failed to persist delegation failure: {err:#}"))
            })?;
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                Some(&lifecycle_delta),
                &detached_child,
                &wait_refresh,
            );
            (revision, lifecycle_delta, detached_child, wait_refresh)
        };

        if let Some(runtime) = detached_child.runtime {
            if let Err(err) =
                shutdown_removed_runtime(runtime, &format!("failed delegation `{delegation_id}`"))
            {
                eprintln!("delegation cleanup warning> {err:#}");
            }
        }
        self.dispatch_delegation_wait_resumes(revision, wait_refresh.dispatch_parents);
        Ok(())
    }

    pub(super) fn start_delegation_child_turn(
        &self,
        delegation_id: &str,
        child_session_id: &str,
        runtime_prompt: String,
    ) -> TurnDispatchDeliveryOutcome {
        #[cfg(test)]
        if runtime_prompt.contains(TEST_FORCE_DELEGATION_START_FAILURE_PROMPT) {
            return TurnDispatchDeliveryOutcome::Rejected(ApiError::internal(
                "forced delegation start failure",
            ));
        }
        if let Err(error) =
            self.ensure_delegation_can_start_child_turn(delegation_id, child_session_id)
        {
            return TurnDispatchDeliveryOutcome::Rejected(error);
        }
        // A test can hold the child here, after its best-effort bind and
        // before its admission, as a late-scheduled thread would be.
        #[cfg(test)]
        {
            let stall = self
                .inner
                .lock()
                .expect("state mutex poisoned")
                .test_delegation_child_admission_stall;
            if let Some(stall) = stall {
                std::thread::sleep(stall);
            }
        }
        // The initial delegation prompt is host-authored. Requester messages
        // still enter through dispatch_turn and its evaluator-taint guard.
        let dispatch = match self.dispatch_turn_with_followup(
            child_session_id,
            SendMessageRequest {
                text: runtime_prompt,
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
            None,
        ) {
            Ok(dispatch) => dispatch,
            Err(error) => return TurnDispatchDeliveryOutcome::Rejected(error),
        };
        match dispatch {
            DispatchTurnResult::Dispatched(dispatch)
            | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
                deliver_turn_dispatch(self, dispatch)
            }
            DispatchTurnResult::Queued => TurnDispatchDeliveryOutcome::Held { error: None },
        }
    }

    fn ensure_delegation_can_start_child_turn(
        &self,
        delegation_id: &str,
        child_session_id: &str,
    ) -> Result<(), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let delegation = inner
            .find_delegation_index(delegation_id)
            .and_then(|index| inner.delegations.get(index))
            .ok_or_else(|| ApiError::not_found("delegation not found"))?;
        if delegation.child_session_id != child_session_id {
            return Err(ApiError::conflict("delegation child session mismatch"));
        }
        if delegation_is_terminal(delegation.status) {
            return Err(ApiError::conflict(DELEGATION_NO_LONGER_STARTABLE_MESSAGE));
        }
        Ok(())
    }
}
