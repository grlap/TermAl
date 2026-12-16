// Proves exact recovery on the naming route. Selection installation,
// persistence and notice delivery still belong to roots.rs.

use super::shared_worktree_warning::engram_shared_worktree_warning_locked;
use super::{EngramSourceRootResponse, EngramWorkSourceRoot, engram_work_source_root_for_work};
use crate::engram::host_adapter::{
    EngramAuthorityStoreKey, EngramBindingTarget, EngramControlWorkBinding,
};
use crate::engram::named_root::{
    EngramAuthorityPhase, EngramNamedRootEvent, EngramNamedRootJournal, EngramNamedRootKind,
    EngramNamedRootReadResponse, EngramNamedRootReceipt, EngramRootEventReply,
    engram_authority_work_unresolved, engram_journal_names_work, engram_root_event_matches_state,
    engram_root_journal, engram_same_recovery_run,
};
use crate::state::{AppState, StateInner};
use crate::wire::ApiError;
use chrono::DateTime;
use std::time::Instant;

impl AppState {
    pub(crate) fn engram_exact_recovery_binding_is_current_locked(
        inner: &StateInner,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
    ) -> bool {
        Self::engram_root_work_is_current_locked(inner, target, Some(binding), None)
            && inner
                .find_session_index(&target.connection.session_id)
                .is_some_and(|index| {
                    inner.sessions[index].engram.active_cached_work_binding() == Some(binding)
                })
    }

    /// An interrupted exact recovery keeps its original journal, but only a
    /// fresh request may reinstall the selection using current held authority.
    pub(crate) fn discard_interrupted_exact_named_root_recovery_locked(
        &self,
        inner: &mut StateInner,
        store: &EngramAuthorityStoreKey,
        work_id: &str,
    ) -> Result<bool, ApiError> {
        let Some((index, owner)) = inner
            .engram_work_naming_history
            .iter()
            .enumerate()
            .find_map(|(index, history)| {
                (&history.store == store && history.work_id == work_id)
                    .then_some(history.transition.as_ref())
                    .flatten()
                    .filter(|owner| owner.phase == EngramAuthorityPhase::ExactRecovery)
                    .map(|owner| (index, owner))
            })
        else {
            return Ok(false);
        };
        if inner
            .engram_naming_in_flight
            .contains_key(&(store.clone(), work_id.to_owned()))
        {
            return Err(ApiError::conflict(
                "exact named-root recovery is still in progress",
            ));
        }
        if let Some(selected) =
            engram_work_source_root_for_work(&inner.engram_work_source_roots, store, work_id)
        {
            let owns_selection = inner.engram_work_naming_history[index]
                .acknowledged_root_binding
                .as_ref()
                .is_some_and(|recorded| {
                    recorded.binding == owner.binding && recorded.selection == *selected
                });
            if !owns_selection {
                return Err(ApiError::conflict(
                    "the interrupted recovery no longer owns this named-root selection",
                ));
            }
            let selected = selected.clone();
            inner
                .engram_work_source_roots
                .retain(|root| root != &selected);
            if let Some(record) = inner.session_mut(&selected.named_by_session) {
                record.engram.roots_named_in_turn.retain(|mark| {
                    mark.store != selected.store
                        || mark.claim_id != selected.claim_id
                        || mark.generation != selected.generation
                });
            }
        }
        let history = &mut inner.engram_work_naming_history[index];
        history.acknowledged_root_binding = None;
        history.transition = None;
        self.commit_engram_root_locked(inner).map_err(|error| {
            ApiError::internal(format!("failed to discard an unpublished root: {error:#}"))
        })?;
        Ok(true)
    }
}

pub(super) struct ExactNamedRootRecovery {
    pub(super) event: EngramNamedRootEvent,
    pub(super) receipt: Option<EngramNamedRootReceipt>,
    journal: EngramNamedRootJournal,
}

impl ExactNamedRootRecovery {
    pub(super) fn capture(
        journal: Option<&EngramNamedRootJournal>,
        binding: &EngramControlWorkBinding,
        session: &str,
        generation: u64,
    ) -> Result<Self, ApiError> {
        let missing = || {
            ApiError::conflict(
                "exact named-root recovery requires the original local naming intent or confirmed receipt",
            )
        };
        let journal = journal
            .filter(|journal| {
                journal.read_binding.as_ref() == Some(binding)
                    && !journal.obsolete
                    && journal.retirement.is_none()
                    && journal.reconciliation.is_none()
            })
            .ok_or_else(missing)?;
        let (event, receipt) = match (&journal.pending, &journal.confirmed) {
            (Some(event), _) => (event, None),
            (None, Some((event, receipt))) => (event, Some(receipt)),
            (None, None) => return Err(missing()),
        };
        if event.kind != EngramNamedRootKind::Bound
            || event.end_reason.is_some()
            || event.reporter != session
            || event.root.named_by_session != session
            || event.root.store != journal.store
            || event.root.work_id != binding.work_id
            || event.root.claim_id != binding.claim_id
            || event.root.claim_fence != binding.claim_fence
            || event.root.generation != generation
        {
            return Err(ApiError::conflict(
                "the retained naming does not match this reporter, claim, fence and generation",
            ));
        }
        Ok(Self {
            event: event.clone(),
            receipt: receipt.cloned(),
            journal: journal.clone(),
        })
    }

    pub(super) fn check_path(&self, path: Option<&(String, String)>) -> Result<(), ApiError> {
        if !path.is_some_and(|(root, common_dir)| {
            *root == self.event.root.root && *common_dir == self.event.root.common_dir_key
        }) {
            return Err(ApiError::conflict(
                "the worktree and repository do not match the original named root",
            ));
        }
        Ok(())
    }

    pub(super) fn check_current(
        &self,
        inner: &StateInner,
        store: &EngramAuthorityStoreKey,
        selected: Option<&EngramWorkSourceRoot>,
        proof: &EngramNamedRootReadResponse,
    ) -> Result<(), ApiError> {
        let root = &self.event.root;
        if inner.engram_source_root_generation < root.generation
            || selected.is_some_and(|selected| selected != root)
            || engram_work_source_root_for_work(
                &inner.engram_work_source_roots,
                store,
                &root.work_id,
            ) != selected
            || engram_root_journal(&inner.engram_named_root_journal, store, &root.claim_id)
                != Some(&self.journal)
        {
            return Err(ApiError::conflict(
                "a different selection or journal owns this named-root recovery",
            ));
        }
        self.check_proof(proof)?;
        let next = proof.frontier();
        if inner.engram_work_naming_history.iter().any(|history| {
            &history.store == store
                && history.work_id == root.work_id
                && (history.known_generation > root.generation
                    || history.unresolved_runs.iter().any(|unresolved| {
                        self.journal
                            .read_binding
                            .as_ref()
                            .is_none_or(|binding| !engram_same_recovery_run(unresolved, binding))
                    })
                    || history.frontier.as_ref().is_some_and(|current| {
                        next.as_ref().is_none_or(|next| {
                            current.run_generation > next.run_generation
                                || current.run_id == next.run_id
                                    && current.position.position > next.position.position
                        })
                    }))
        }) || inner.engram_named_root_journal.iter().any(|other| {
            &other.store == store
                && other.claim_id != root.claim_id
                && engram_journal_names_work(other, &root.work_id)
                && other.requires_reconciliation()
        }) {
            return Err(ApiError::conflict(
                "a newer naming or unsettled transition prevents exact named-root recovery",
            ));
        }
        Ok(())
    }

    fn check_proof(&self, proof: &EngramNamedRootReadResponse) -> Result<(), ApiError> {
        let live = proof.claim.as_ref().is_some_and(|claim| {
            claim.state == "active"
                && claim.holder.as_deref() == Some(self.event.reporter.as_str())
                && claim.fence == Some(self.event.root.claim_fence)
                && claim.expires_at.as_deref().is_some_and(|expires_at| {
                    DateTime::parse_from_rfc3339(expires_at)
                        .is_ok_and(|expires_at| expires_at > chrono::Utc::now())
                })
        });
        if !live
            || matches!(proof.run.state.as_str(), "completed" | "cancelled")
            || !engram_root_event_matches_state(&self.event, Some(&proof.named_root))
        {
            return Err(ApiError::conflict(
                "Engram does not confirm the original bound root and its live claim authority",
            ));
        }
        if let Some(receipt) = &self.receipt {
            self.check_receipt(receipt, proof)?;
        }
        Ok(())
    }

    fn check_receipt(
        &self,
        receipt: &EngramNamedRootReceipt,
        proof: &EngramNamedRootReadResponse,
    ) -> Result<(), ApiError> {
        if !self.event.matches_receipt(receipt)
            || !proof.latest_event.as_ref().is_some_and(|latest| {
                latest.event == receipt.event && latest.position == receipt.position
            })
        {
            return Err(ApiError::conflict(
                "the original naming receipt does not match the latest canonical binding",
            ));
        }
        Ok(())
    }

    pub(super) fn check_reply(
        &self,
        original: &EngramNamedRootReadResponse,
        reply: &EngramRootEventReply,
    ) -> Result<(), ApiError> {
        self.check_readback(original, &reply.proof, &reply.receipt)
    }

    pub(super) fn readback(
        &self,
        state: &AppState,
        target: &EngramBindingTarget,
        original: &EngramNamedRootReadResponse,
        reply: &EngramRootEventReply,
        deadline: Instant,
    ) -> Result<EngramNamedRootReadResponse, ApiError> {
        let proof = Self::read_focused_proof(state, target, &reply.owner.binding, deadline)?;
        self.check_readback(original, &proof, &reply.receipt)?;
        Ok(proof)
    }

    /// A duplicate recovery verifies the existing selection without taking
    /// over the published owner or staging another opening.
    pub(super) fn validate_published_selection(
        &self,
        state: &AppState,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: Instant,
    ) -> Result<EngramSourceRootResponse, ApiError> {
        let root = &self.event.root;
        let (proof, held) = Self::read_focused_proof_with_held(state, target, binding, deadline)?;
        let inner = state.inner.lock().expect("state mutex poisoned");
        self.check_current(&inner, &root.store, Some(root), &proof)?;
        if self.receipt.is_none()
            || engram_authority_work_unresolved(&inner, &root.store, &root.work_id)
            || !AppState::engram_exact_recovery_binding_is_current_locked(&inner, target, binding)
        {
            return Err(ApiError::conflict(
                "the existing named-root selection has no current published recovery authority",
            ));
        }
        let mut notice = format!(
            "`{}` already names {} as its source root.",
            root.short_ref, root.root
        );
        if let Some(warning) = engram_shared_worktree_warning_locked(
            &inner,
            &self.event.reporter,
            &root.store,
            &root.work_id,
            &root.short_ref,
            &root.root,
            &root.common_dir_key,
            &held,
        ) {
            notice = format!("{notice} {warning}");
        }
        Ok(EngramSourceRootResponse {
            work_ref: root.short_ref.clone(),
            work_id: root.work_id.clone(),
            root: Some(root.root.clone()),
            source_basis: None,
            unmeasured: None,
            generation: root.generation,
            sealed: None,
            evaluation_notice: None,
            notice,
        })
    }

    fn read_focused_proof(
        state: &AppState,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: Instant,
    ) -> Result<EngramNamedRootReadResponse, ApiError> {
        Self::read_focused_proof_with_held(state, target, binding, deadline).map(|(proof, _)| proof)
    }

    fn read_focused_proof_with_held(
        state: &AppState,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: Instant,
    ) -> Result<
        (
            EngramNamedRootReadResponse,
            crate::engram::host_adapter::EngramHeldClaims,
        ),
        ApiError,
    > {
        let held = target
            .adapter
            .read_held_claims(
                &target.connection,
                target
                    .rpc_timeout_until(deadline)
                    .map_err(|error| ApiError::bad_gateway(error.to_string()))?,
            )
            .map_err(|error| ApiError::bad_gateway(error.to_string()))?;
        if !held
            .items
            .iter()
            .any(|item| item.focused && item.control_binding.as_ref() == Some(binding))
        {
            return Err(ApiError::conflict(
                "the original held claim is no longer focused for exact recovery",
            ));
        }
        let proof = state.read_engram_authority_proof_until(target, binding, deadline)?;
        Ok((proof, held))
    }

    fn check_readback(
        &self,
        original: &EngramNamedRootReadResponse,
        proof: &EngramNamedRootReadResponse,
        receipt: &EngramNamedRootReceipt,
    ) -> Result<(), ApiError> {
        self.check_receipt(receipt, original)?;
        self.check_receipt(receipt, proof)?;
        self.check_proof(proof)
    }
}
