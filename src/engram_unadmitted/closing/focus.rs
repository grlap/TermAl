// A closing read can discover a different focused held claim or a forward
// revision of the same claim. It cannot change the closed turn's scope or
// report. Validate one prospective root off-thread; publish its cache only
// while the same session is still between turns.

use super::closing_focus_publication_allowed;
use super::runtime_observation_same_root;
use crate::engram_check::engram_exact_path_key;
use crate::engram_control_mode::session_resource_reset_in_progress;
use crate::engram_held_claims::{
    EngramBindingPreference, EngramHeldClaims, select_engram_held_binding,
};
use crate::engram_host_adapter::{
    EngramAuthorityStoreKey, EngramBindingTarget, EngramControlRequest, EngramControlWorkBinding,
    EngramSessionState, parse_engram_result,
};
use crate::engram_named_root::{
    EngramNamedRootKind, EngramNamedRootReadResponse, EngramNamedRootState, EngramRootCapture,
    EngramSourceRootState, engram_named_at_matches, engram_root_capture_explained_locked,
    engram_root_journal, mark_stale_other_claim_holders_unheld_locked,
};
use crate::engram_root_authority::{
    engram_authority_work_unresolved, engram_learn_canonical_history,
    engram_proof_keeps_acknowledged_history, engram_same_recovery_run,
};
use crate::engram_source::{
    engram_named_selection_capture_pending, engram_turn_capture_pending,
    engram_work_source_root_for_claim,
};
use crate::engram_unadmitted::capture::EngramRuntimeClosingJob;
use crate::messages::push_message_on_record;
use crate::state::{AppState, SessionRecord, StateInner};
use crate::turns::stamp_now;
use crate::wire::{ApiError, Author, Message, SessionStatus};
use anyhow::Result;
use std::path::Path as FsPath;

// Focus chooses a future opening, not the owner of an already observed turn.
// Continue only an exact, still-held claim and the named root confirmed at
// that turn's start. An omitted, unavailable or changed claim proves nothing.
pub(super) fn runtime_observation_keeps_opening_scope(
    job: &EngramRuntimeClosingJob,
    held: &EngramHeldClaims,
) -> bool {
    let Some(binding) = job.scope.binding.as_ref() else {
        return false;
    };
    let Some(opening) = job.trace.opening_root.as_ref() else {
        return false;
    };
    !job.trace.source_attribution_uncertain
        && opening.store == job.scope.store
        && &opening.binding == binding
        && matches!((&opening.provenance, &job.scope.root), (
            EngramRootCapture::Recorded { generation, state: EngramSourceRootState::Named, workspace_id },
            EngramNamedRootState::Bound { generation: current, workspace_id: root, .. }
        ) if generation == current && workspace_id == root)
        && held.items.iter().any(|claim| {
            claim.work_id == binding.work_id
                && claim.claim_id == binding.claim_id
                && claim.claim_fence == binding.claim_fence
                && claim.control_binding.as_ref() == Some(binding)
        })
}

pub(super) fn runtime_observation_forward_revision(
    previous: &EngramControlWorkBinding,
    current: &EngramControlWorkBinding,
) -> bool {
    previous.work_revision < current.work_revision
        && EngramControlWorkBinding {
            work_revision: current.work_revision,
            ..previous.clone()
        } == *current
}

fn runtime_observation_can_recover_named_root(
    inner: &StateInner,
    record: &SessionRecord,
    job: &EngramRuntimeClosingJob,
    binding: &EngramControlWorkBinding,
) -> bool {
    if record.engram.work_binding.is_some()
        || record.engram.named_root.is_some()
        || record.engram.pending_naming_selection.is_some()
        || record.engram.runtime_closed_turn_ref.as_ref() != Some(&job.trace.host_turn_ref)
        || !matches!(&job.scope.root, EngramNamedRootState::None)
    {
        return false;
    }
    let store = &job.scope.store;
    let Some(root) = engram_work_source_root_for_claim(
        &inner.engram_work_source_roots,
        store,
        &binding.work_id,
        &binding.claim_id,
    )
    .filter(|root| root.named_by_session == record.session.id) else {
        return false;
    };
    let root_key = engram_exact_path_key(FsPath::new(&root.root));
    let matching = inner.engram_work_source_roots.iter().filter(|entry| {
        &entry.store == store
            && (entry.work_id == root.work_id
                || (entry.common_dir_key == root.common_dir_key
                    && engram_exact_path_key(FsPath::new(&entry.root)) == root_key))
    });
    matching.take(2).count() == 1
        && engram_root_journal(&inner.engram_named_root_journal, store, &binding.claim_id)
            .is_some_and(|journal| {
                !journal.obsolete
                    && !journal.requires_reconciliation()
                    && journal
                        .read_binding
                        .as_ref()
                        .is_some_and(|previous| engram_same_recovery_run(previous, binding))
                    && journal.confirmed.as_ref().is_some_and(|(event, _)| {
                        event.kind == EngramNamedRootKind::Bound && event.root.same_name(root)
                    })
            })
}

impl AppState {
    pub(crate) fn refresh_runtime_observation_focus(
        &self,
        session: &str,
        job: &EngramRuntimeClosingJob,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> Result<(), ApiError> {
        self.refresh_runtime_observation_focus_checked(
            session, job, target, binding, deadline, false, false,
        )
        .map(|_| ())
    }

    /// The publication after a turn that is reported under the claim it
    /// opened with, which the session still holds: the session's turns leave
    /// that claim for the focused one, and the next prompt is told so, with
    /// the write that returns them.
    pub(crate) fn refresh_runtime_observation_focus_after_report(
        &self,
        session: &str,
        job: &EngramRuntimeClosingJob,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> Result<(), ApiError> {
        self.refresh_runtime_observation_focus_checked(
            session, job, target, binding, deadline, false, true,
        )
        .map(|_| ())
    }

    /// The tracker's focus as a closing pass of `job` reads it.
    fn read_closing_focus(
        job: &EngramRuntimeClosingJob,
        target: &EngramBindingTarget,
        deadline: std::time::Instant,
    ) -> Result<Option<EngramControlWorkBinding>, ApiError> {
        target
            .adapter
            .read_work_binding(
                &job.scope.connection,
                EngramBindingPreference {
                    current: job.scope.binding.as_ref(),
                },
                target
                    .rpc_timeout_until(deadline)
                    .map_err(|_| ApiError::conflict("focus refresh spent its closing budget"))?,
            )
            .map_err(|_| ApiError::conflict("the focus could not be read again"))
    }

    /// Publishes `binding` as the session's association for a later
    /// opening. Nothing is published while the session's next opening waits
    /// for another turn's closing job (`closing_focus_publication_allowed`).
    /// `revalidate` is the publication after the closing job of a held turn
    /// ended by a failure. It goes on only while the next opening waits for
    /// that very job, and it reads the held claims once more as its last
    /// step before the installation, after the focused item's root proof and
    /// after any wait for that item's authority image: a tracker-only change
    /// during either is seen by no local fence. That one read gives both the
    /// focus and what the tracker says of the claim the closed turn opened
    /// with. A focus that is then on the closed turn's own item again
    /// publishes nothing and answers `false`.
    /// `announce` is the publication that takes a session's turns off the
    /// item its closed turn opened with: the installed association comes
    /// with a line for the next prompt
    /// (`runtime_observation_focus_moved_notice`), set under the lock that
    /// installs it, so no prompt opens on the new item without it.
    #[allow(clippy::too_many_arguments)]
    fn refresh_runtime_observation_focus_checked(
        &self,
        session: &str,
        job: &EngramRuntimeClosingJob,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
        revalidate: bool,
        announce: bool,
    ) -> Result<bool, ApiError> {
        let store = &job.scope.store;
        let recovering_unbound = job.scope.binding.is_none();
        let revision_only = job
            .scope
            .binding
            .as_ref()
            .is_some_and(|previous| runtime_observation_forward_revision(previous, binding));
        let (generation, was_settled) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            job.scope.require_current(&inner, session).map_err(|_| {
                ApiError::conflict("the closing scope changed before focus refresh")
            })?;
            let index = inner
                .find_session_index(session)
                .ok_or_else(|| ApiError::conflict("the observing session disappeared"))?;
            let record = &inner.sessions[index];
            if engram_named_selection_capture_pending(record) {
                return Err(ApiError::conflict(
                    "prospective focus publication waits for acknowledged predecessors' durable captures or their own terminal outcomes",
                ));
            }
            if !matches!(
                record.session.status,
                SessionStatus::Idle | SessionStatus::Error
            ) || record.engram.unadmitted_active_turn.is_some()
            {
                return Err(ApiError::conflict("another turn already owns its opening"));
            }
            let settled = !engram_authority_work_unresolved(&inner, store, &binding.work_id);
            if recovering_unbound
                && (!settled
                    || !runtime_observation_can_recover_named_root(&inner, record, job, binding))
            {
                return Err(ApiError::conflict(
                    "unbound recovery needs this session's exact acknowledged named root",
                ));
            }
            if revision_only
                && (!settled || !matches!(&job.scope.root, EngramNamedRootState::Bound { .. }))
            {
                return Err(ApiError::conflict(
                    "revision refresh requires a settled acknowledged named root",
                ));
            }
            (record.active_turn_generation, settled)
        };
        let current = |inner: &StateInner| {
            let Some(index) = inner.find_session_index(session) else {
                return false;
            };
            let record = &inner.sessions[index];
            !self
                .runtime_observation_lifetime
                .stopping
                .load(std::sync::atomic::Ordering::Acquire)
                && record.active_turn_generation == generation
                && target.budget_clock.now() < deadline
                && matches!(
                    record.session.status,
                    SessionStatus::Idle | SessionStatus::Error
                )
                && record.engram.unadmitted_active_turn.is_none()
                && closing_focus_publication_allowed(
                    &record.engram,
                    &job.trace.host_turn_ref,
                    revalidate,
                )
                && !engram_named_selection_capture_pending(record)
                && record.engram.source_root_bind_owner.is_none()
                && !record.runtime_stop_in_progress
                && !record.engram.observation_delete_requested
                && !session_resource_reset_in_progress(inner, record)
                && (!recovering_unbound
                    || runtime_observation_can_recover_named_root(inner, record, job, binding))
                && Self::engram_root_runtime_is_current(record, &target.runtime_snapshot)
                && job.scope.require_current(inner, session).is_ok()
                && target
                    .source_root_read_fence
                    .same_store(inner, &target.project_id)
                && target
                    .source_root_read_fence
                    .still_current(inner, store, binding)
                && Self::engram_source_root_target_locked(inner, session)
                    .ok()
                    .flatten()
                    .is_some_and(|now| {
                        now.connection == target.connection
                            && now.settings.same_work_service_settings(&target.settings)
                    })
        };
        if !current(&self.inner.lock().expect("state mutex poisoned")) {
            return Err(ApiError::conflict(
                "focus refresh no longer owns the session",
            ));
        }
        // Read first. Preparing an owner would withdraw a settled work's
        // authority even when this prospective refresh is refused.
        let proof = target
            .adapter
            .request(
                &target.connection,
                &EngramControlRequest::NamedRootRead {
                    run_id: binding.run_id.clone(),
                    claim_id: binding.claim_id.clone(),
                },
                target
                    .rpc_timeout_until(deadline)
                    .map_err(|_| ApiError::conflict("focus refresh spent its closing budget"))?,
            )
            .and_then(parse_engram_result::<EngramNamedRootReadResponse>)
            .map_err(|_| ApiError::conflict("the focused claim's root proof is unavailable"))?;
        proof.validate_authority(store, binding)?;
        // The named-root history can stay intact across a live claim
        // renewal. Recovery must not publish the earlier held-claim view
        // when this later read proves a different association.
        let lease_end = if recovering_unbound {
            let claim = proof
                .claim
                .as_ref()
                .filter(|claim| {
                    claim.state == "active"
                        && claim.fence == Some(binding.claim_fence)
                        && claim.holder.as_deref() == Some(session)
                })
                .ok_or_else(|| {
                    ApiError::conflict(
                        "the named-root proof does not confirm the held claim association",
                    )
                })?;
            // The claim's revision is independent of the work revision.
            let end = claim
                .expires_at
                .as_deref()
                .and_then(|expires| chrono::DateTime::parse_from_rfc3339(expires).ok())
                .ok_or_else(|| {
                    ApiError::conflict("the named-root proof has no valid lease timestamp")
                })?;
            Some(end)
        } else {
            None
        };
        if revision_only && !runtime_observation_same_root(&proof.named_root, &job.scope.root) {
            return Err(ApiError::conflict(
                "revision refresh cannot change the acknowledged root",
            ));
        }
        let (selected, settled_history) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !current(&inner) {
                return Err(ApiError::conflict(
                    "the session changed during focus refresh",
                ));
            }
            if was_settled && engram_authority_work_unresolved(&inner, store, &binding.work_id) {
                return Err(ApiError::conflict(
                    "another owner changed the settled work during focus refresh",
                ));
            }
            let selected = engram_work_source_root_for_claim(
                &inner.engram_work_source_roots,
                store,
                &binding.work_id,
                &binding.claim_id,
            );
            let root_matches = match &proof.named_root {
                EngramNamedRootState::Bound {
                    workspace_id,
                    generation,
                    named_at,
                } => {
                    selected.is_some_and(|root| {
                        root.root == *workspace_id
                            && u64::try_from(*generation).ok() == Some(root.generation)
                            && engram_named_at_matches(&root.named_at, named_at)
                    }) && engram_root_journal(
                        &inner.engram_named_root_journal,
                        store,
                        &binding.claim_id,
                    )
                    .is_some_and(|journal| {
                        !journal.requires_reconciliation() && proof.covers(journal)
                    })
                }
                EngramNamedRootState::None | EngramNamedRootState::UnboundByRelease { .. } => {
                    selected.is_none()
                }
                EngramNamedRootState::Unknown => false,
            };
            if !root_matches {
                return Err(ApiError::conflict(
                    "the focused claim's root does not match the acknowledged local selection",
                ));
            }
            let settled_history =
                (!engram_authority_work_unresolved(&inner, store, &binding.work_id)).then(|| {
                    inner
                        .engram_work_naming_history
                        .iter()
                        .find(|history| {
                            &history.store == store && history.work_id == binding.work_id
                        })
                        .expect("settled work has acknowledged history")
                        .clone()
                });
            (selected.cloned(), settled_history)
        };
        if let Some(history) = &settled_history {
            let learns_nothing = if let Some(root) = &selected {
                self.engram_root_read_learns_nothing(root, binding, &Ok(proof.clone()))
            } else {
                let mut learned = history.clone();
                history
                    .proofs
                    .iter()
                    .any(|previous| engram_same_recovery_run(&previous.binding, binding))
                    && engram_proof_keeps_acknowledged_history(history, binding, &proof).is_ok()
                    && engram_learn_canonical_history(&mut learned, &proof).is_ok()
                    && learned == *history
                    && !matches!(proof.run.state.as_str(), "completed" | "cancelled")
            };
            if !learns_nothing {
                return Err(ApiError::conflict(
                    "the focused work needs authority recovery before a later opening",
                ));
            }
        } else {
            // Only already-unresolved work needs the existing complete-image
            // owner. All proof and session checks precede its preparation.
            if !current(&self.inner.lock().expect("state mutex poisoned")) {
                return Err(ApiError::conflict(
                    "focus refresh changed before authority preparation",
                ));
            }
            let owner = self.prepare_engram_authority_until(store, binding, deadline)?;
            {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if !current(&inner) {
                    return Err(ApiError::conflict(
                        "focus refresh changed during authority preparation",
                    ));
                }
                Self::learn_engram_authority_locked(&mut inner, store, &owner, &proof)?;
            }
            // No recovery batch or naming replay. Other unresolved facts
            // keep the existing owner guarded.
            self.publish_engram_authority_image_until(store, &owner, deadline)?;
        }
        if recovering_unbound {
            // Root lifecycle facts can remain unchanged when a handoff
            // offer withdraws bindability or the holder revises the work.
            // Require a fresh, exact held row after reading the root proof.
            let held = target
                .adapter
                .read_held_claims(
                    &target.connection,
                    target.rpc_timeout_until(deadline).map_err(|_| {
                        ApiError::conflict("restart recovery spent its closing budget")
                    })?,
                )
                .map_err(|_| ApiError::conflict("the held claim could not be revalidated"))?;
            if !held.items.iter().any(|claim| {
                claim.work_id == binding.work_id
                    && claim.claim_id == binding.claim_id
                    && claim.claim_fence == binding.claim_fence
                    && claim.control_binding.as_ref() == Some(binding)
            }) {
                return Err(ApiError::conflict(
                    "the exact work binding is no longer held",
                ));
            }
        }
        // What the line for the next prompt may say depends on what the
        // tracker says of the claim the closed turn opened with. After a
        // reported turn the pass that prepared the report has just read it
        // held. After a failure the last such read is as old as the failed
        // attempts, so the held claims are read again here. The focus is
        // taken from that same read, by the selection every focus read
        // makes: a second read could answer after that claim had ended and
        // still select the same item, and the line would then name a return
        // to a claim the session no longer holds.
        let mut left_claim = EngramLeftClaim::Held;
        if revalidate {
            // Every remote read and every wait for the store lies behind
            // this read; only the installation under the state lock follows.
            let held = target
                .adapter
                .read_held_claims(
                    &job.scope.connection,
                    target.rpc_timeout_until(deadline).map_err(|_| {
                        ApiError::conflict("focus refresh spent its closing budget")
                    })?,
                )
                .map_err(|_| ApiError::conflict("the focus could not be read again"))?;
            if let Some(left) = job.scope.binding.as_ref() {
                left_claim = EngramLeftClaim::read(&held, left);
            }
            let focused = select_engram_held_binding(
                held.items,
                held.omitted,
                EngramBindingPreference {
                    current: job.scope.binding.as_ref(),
                },
            );
            if focused.as_ref() != Some(binding) {
                if focused.is_some_and(|focused| closing_focus_is_on_own_item(job, &focused)) {
                    return Ok(false);
                }
                return Err(ApiError::conflict(
                    "the focus changed again during its publication",
                ));
            }
        }
        // Remote proof/recovery work must not hold the retirement barrier.
        // Only the final cache mutation and its persistence need to drain
        // before restore; a stopped worker cannot enter this publication.
        let _install = self
            .runtime_observation_lifetime
            .enter("focus")
            .ok_or_else(|| ApiError::conflict("focus refresh stopped before publication"))?;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if !current(&inner)
            || engram_authority_work_unresolved(&inner, store, &binding.work_id)
            || settled_history.as_ref().is_some_and(|expected| {
                inner
                    .engram_work_naming_history
                    .iter()
                    .find(|history| &history.store == store && history.work_id == binding.work_id)
                    != Some(expected)
            })
        {
            return Err(ApiError::conflict(
                "focus refresh changed before publication",
            ));
        }
        if lease_end.is_some_and(|end| end <= chrono::Utc::now()) {
            return Err(ApiError::conflict(
                "the claim lease expired before focus publication",
            ));
        }
        let index = inner
            .find_session_index(session)
            .expect("validated focus refresh session");
        let previous_binding = inner.sessions[index].engram.work_binding.clone();
        let previous_root = inner.sessions[index].engram.named_root.clone();
        inner.sessions[index].engram.work_binding = Some(binding.clone());
        inner.sessions[index].engram.named_root = Some(proof.named_root);
        if engram_root_capture_explained_locked(&inner, session).is_err() {
            inner.sessions[index].engram.work_binding = previous_binding;
            inner.sessions[index].engram.named_root = previous_root;
            return Err(ApiError::conflict(
                "the prospective opening is not confirmed",
            ));
        }
        if let Err(error) = self.persist_session_internal_locked(&inner, session) {
            inner.sessions[index].engram.work_binding = previous_binding;
            inner.sessions[index].engram.named_root = previous_root;
            return Err(ApiError::internal(format!(
                "saving prospective focus: {error}"
            )));
        }
        // The item left is the one the closed turn opened with. The session's
        // own association says the same while it has one; a session restored
        // after a restart has none until its next opening.
        if let Some(left) = job
            .scope
            .binding
            .as_ref()
            .filter(|left| announce && left.work_id != binding.work_id)
        {
            let label = |of: &EngramControlWorkBinding| {
                engram_work_source_root_for_claim(
                    &inner.engram_work_source_roots,
                    store,
                    &of.work_id,
                    &of.claim_id,
                )
                .map(|root| root.short_ref.clone())
            };
            let notice = runtime_observation_focus_moved_notice(
                label(left).as_deref(),
                label(binding).as_deref(),
                left_claim,
            );
            inner.sessions[index]
                .engram
                .set_pending_source_root_line(notice);
        }
        inner.sessions[index]
            .engram
            .clear_unheld_work_binding_matching(&binding);
        mark_stale_other_claim_holders_unheld_locked(&mut inner, store, session, binding);
        Ok(true)
    }

    /// Publishes the tracker's focus after the closing job of a turn ended
    /// by a failure, when a pass of that job had found the focus on another
    /// item. What that pass read is as old as the failed attempts, and the
    /// last pass may have read no focus at all, so nothing of it is used:
    /// the focus is read now, within one call's budget of this publication's
    /// own, and once more as the last step before the installation. A focus
    /// on the closed turn's own item leaves nothing to publish, and the
    /// session's association stands. No answer, no focused item, or a focus
    /// that changes during the publication publishes nothing and is a
    /// refusal, as is a session that has no connection left to ask. Once
    /// the session's next opening no longer waits for this job, nothing is
    /// published and nothing is said: a later turn's closing read decides.
    pub(crate) fn refresh_runtime_observation_focus_after_failure(
        &self,
        session: &str,
        job: &EngramRuntimeClosingJob,
        target: Option<&EngramBindingTarget>,
    ) -> Result<(), ApiError> {
        let target =
            target.ok_or_else(|| ApiError::conflict("the session cannot read the focus again"))?;
        let deadline = target.budget_clock.now() + target.settings.call_timeout();
        let focused = Self::read_closing_focus(job, target, deadline)?
            .ok_or_else(|| ApiError::conflict("no held item is focused any more"))?;
        if closing_focus_is_on_own_item(job, &focused) {
            return Ok(());
        }
        self.refresh_runtime_observation_focus_checked(
            session, job, target, &focused, deadline, true, true,
        )
        .map(|_| ())
    }

    pub(crate) fn notice_runtime_observation_focus_refusal(
        &self,
        session: &str,
        job: &EngramRuntimeClosingJob,
        generation: u64,
        reported: bool,
        after_failure: bool,
    ) -> Result<()> {
        let Some(_install) = self.runtime_observation_lifetime.enter("focus_notice") else {
            return Ok(());
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session) else {
            return Ok(());
        };
        let record = &inner.sessions[index];
        // A refusal of this old refresh must not overwrite a newer opening,
        // binding, reset or deletion's notice. It never changes the old report.
        if self
            .runtime_observation_lifetime
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
            || record.active_turn_generation != generation
            || !matches!(
                record.session.status,
                SessionStatus::Idle | SessionStatus::Error
            )
            || record.engram.unadmitted_active_turn.is_some()
            || record.runtime_stop_in_progress
            || record.engram.observation_delete_requested
            || session_resource_reset_in_progress(&inner, record)
            || job.scope.require_current(&inner, session).is_err()
            // It speaks to the prompt that waits for this job, and to no
            // later turn's successor.
            || !closing_focus_publication_allowed(
                &record.engram,
                &job.trace.host_turn_ref,
                after_failure,
            )
        {
            return Ok(());
        }
        let notice = if engram_named_selection_capture_pending(record) {
            let waiting: Vec<_> = record
                .engram
                .pending_naming_selection
                .as_ref()
                .expect("pending naming capture")
                .predecessors
                .iter()
                .filter(|member| {
                    !member.capture_durable
                        && member.terminal_no_report.is_none()
                        && engram_turn_capture_pending(record, &member.turn_ref)
                })
                .map(|member| member.turn_ref.as_str())
                .collect();
            format!(
                "[TermAl] Prospective focus publication is pending: acknowledged predecessor captures {} are waiting for durable report readback or their own terminal outcome. The current source association is retained. The observation worker continues its existing retries; the named root can apply at a later opening after these captures settle.",
                waiting.join(", ")
            )
        } else if reported {
            "[TermAl] The previous turn's report is retained under its original item. No future source root was installed after the focus change. Name or confirm the focused item's root for a later turn; until then the session's source association still refers to the previous item.".to_owned()
        } else {
            "[TermAl] The previous turn was not reported, and no future source root was installed after the focus change. Name or confirm the focused item's root for a later turn; until then the session's source association still refers to the previous item.".to_owned()
        };
        inner.sessions[index]
            .engram
            .set_pending_source_root_line(notice.clone());
        let message = Message::Text {
            attachments: Vec::new(),
            id: inner.next_message_id(),
            timestamp: stamp_now(),
            author: Author::System,
            text: notice,
            expanded_text: None,
            source: None,
        };
        push_message_on_record(&mut inner.sessions[index], message);
        inner.stamp_session_at_index(index);
        self.commit_session_locked(&mut inner, session).map(|_| ())
    }
}

/// Whether `focused` is the item the closed turn of `job` belongs to. A
/// change within that item, such as a new revision, is not a move to another
/// item and keeps its own refusal.
fn closing_focus_is_on_own_item(
    job: &EngramRuntimeClosingJob,
    focused: &EngramControlWorkBinding,
) -> bool {
    job.scope
        .binding
        .as_ref()
        .is_some_and(|own| own.work_id == focused.work_id)
}

/// What the closing read of a turn whose focus moved left for the session's
/// next opening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngramFocusNoticeRemedy {
    /// The focused item's association was published for a later opening.
    Refreshed,
    /// Nothing was published, and the session has itself named the focused
    /// item's root: that name waits for its own next opening.
    NameStaged,
    /// Nothing was published and no name of the focused item waits.
    NotInstalled,
}

impl EngramFocusNoticeRemedy {
    /// The remedy of a closing read that published the focus (`refreshed`)
    /// or did not, for a session whose staged name is for `focused` or not.
    pub(crate) fn of(
        engram: &EngramSessionState,
        store: &EngramAuthorityStoreKey,
        focused: &EngramControlWorkBinding,
        refreshed: bool,
    ) -> Self {
        if refreshed {
            return Self::Refreshed;
        }
        let staged = engram
            .pending_naming_selection
            .as_ref()
            .is_some_and(|selection| {
                selection.applied_in_generation.is_none()
                    && selection.store == *store
                    && selection.binding.work_id == focused.work_id
                    && selection.binding.claim_id == focused.claim_id
                    && selection.binding.claim_fence == focused.claim_fence
                    && matches!(&selection.root, EngramNamedRootState::Bound { .. })
            });
        if staged {
            Self::NameStaged
        } else {
            Self::NotInstalled
        }
    }
}

pub(crate) fn runtime_observation_focus_notice(
    turn: &str,
    named_work: Option<&str>,
    remedy: EngramFocusNoticeRemedy,
) -> String {
    let remedy = match remedy {
        EngramFocusNoticeRemedy::Refreshed => {
            "The session's source association was refreshed for a later opening. Start another ordinary turn; that earlier turn remains uncaptured."
        }
        EngramFocusNoticeRemedy::NameStaged => {
            "This session has already named that work's root, and it needs no second naming: the first opening after the naming installs it if the session's binding and root are still the ones the naming replaced, and a turn's own source-basis line says where it is measured. No capture is promised until its authority is confirmed. That earlier turn remains uncaptured."
        }
        EngramFocusNoticeRemedy::NotInstalled => {
            "No future source root was installed. Name that work's root for a later turn, then continue; no capture is promised until its authority is confirmed."
        }
    };
    focus_notice_with(turn, named_work, remedy)
}

/// The same refusal for a turn whose closing job could publish nothing
/// because the session's next opening waits for another turn's closing job.
pub(crate) fn runtime_observation_deferred_focus_notice(
    turn: &str,
    named_work: Option<&str>,
) -> String {
    focus_notice_with(
        turn,
        named_work,
        "The closing read of another turn decides the session's source association; the turn named here remains uncaptured.",
    )
}

/// What a read of the held claims says of the claim a closed turn opened
/// with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngramLeftClaim {
    /// The read lists it.
    Held,
    /// The read lists every claim the session holds, and it is not one.
    Ended,
    /// The read lists only some of the session's claims, and it is not
    /// among them: it may be one of those left out.
    Unknown,
}

impl EngramLeftClaim {
    pub(crate) fn read(held: &EngramHeldClaims, left: &EngramControlWorkBinding) -> Self {
        let listed = held.items.iter().any(|claim| {
            claim.work_id == left.work_id
                && claim.claim_id == left.claim_id
                && claim.claim_fence == left.claim_fence
        });
        if listed {
            Self::Held
        } else if held.omitted == 0 {
            Self::Ended
        } else {
            Self::Unknown
        }
    }
}

/// What the first prompt after a published change of the session's item is
/// told: which item the previous turn opened for and which its turns open
/// for now. It says nothing of where the tracker's focus was before: that
/// may have been an item the session does not hold. While the tracker lists
/// the claim the turns left, the line names the write that returns them, on
/// the condition that the session still holds that claim.
/// When the tracker lists every held claim and that one is not among them,
/// the line says so and names no return. When the list was cut short and
/// does not show that claim, the line says that this is not known, and
/// names no return either. Each item is named by the short reference of its
/// local name, when it has one.
pub(crate) fn runtime_observation_focus_moved_notice(
    left: Option<&str>,
    focused: Option<&str>,
    left_claim: EngramLeftClaim,
) -> String {
    let focused = focus_notice_label(focused, "another held item");
    let basis = "a turn's own source-basis line says where it is measured, and a check counts only for the item its turn opened for";
    let step = runtime_observation_focus_return_step(left);
    let left = focus_notice_label(left, ENGRAM_FOCUS_LEFT_ITEM);
    let moved = format!(
        "[TermAl] The previous turn opened for {left}; the tracker now puts this session on {focused}. From this turn on this session's turns open for {focused}, not for {left}: {basis}."
    );
    match left_claim {
        EngramLeftClaim::Held => format!("{moved} {step}"),
        EngramLeftClaim::Ended => format!(
            "[TermAl] The tracker no longer lists this session's claim on {left}. From this turn on this session's turns open for {focused}: {basis}."
        ),
        EngramLeftClaim::Unknown => format!(
            "{moved} The tracker's list of this session's claims was cut short and does not show whether it still holds its claim on {left}."
        ),
    }
}

const ENGRAM_FOCUS_LEFT_ITEM: &str = "the item the previous turn opened with";

/// The write that returns a session's turns to an item it left while it
/// still holds that item's claim. The step is given under that condition,
/// whichever read showed the claim held: the claim can end after any read,
/// during the rest of the publication or before the prompt is read, and a
/// line that rests on an earlier answer must not promise more than it saw.
pub(crate) fn runtime_observation_focus_return_step(left: Option<&str>) -> String {
    let left = focus_notice_label(left, ENGRAM_FOCUS_LEFT_ITEM);
    format!(
        "If this session still holds its claim on {left}, renewing that claim in the tracker moves the focus back: the turn after the one that makes that write opens for {left} again."
    )
}

// A local name's short reference is already public. Never copy a raw
// canonical work/claim id or the retained error body into agent context.
fn focus_notice_label(short_ref: Option<&str>, unnamed: &str) -> String {
    let label: String = short_ref
        .unwrap_or("")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(80)
        .collect();
    if label.trim().is_empty() {
        unnamed.to_owned()
    } else {
        label
    }
}

fn focus_notice_with(turn: &str, named_work: Option<&str>, remedy: &str) -> String {
    let turn: String = turn
        .chars()
        .filter(|ch| !ch.is_control())
        .take(80)
        .collect();
    let work = focus_notice_label(named_work, "another held item");
    format!(
        "[TermAl] Runtime-started turn {turn} not reported to Engram (runtime_observation_scope_changed): source scope changed; not captured because focus moved to {work}. {remedy}"
    )
}
