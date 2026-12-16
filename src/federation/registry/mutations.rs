// Owns content-fenced persistence, configuration and explicit continuity reset. Does not own credentials, transport or runtime execution.
// Split from registry.rs while implementing the new domain foundation.

use crate::engram::host_adapter::EngramBudgetClock;
use crate::federation::entrypoints::{FederationBindingsFence, FederationNativeBindingFence};
use crate::federation::link::FederationLinkLease;
#[cfg(test)]
use crate::federation::mailbox::reference_publication_observe_error;
use crate::federation::registry::identity::{
    FEDERATION_STALE_AUTHORITY, FederationHostIdentity, FederationMembershipState, FederationRole,
    FederationSettings,
};
use crate::federation::registry::placement::FederationPlacementState;
use crate::federation::registry::registry::{
    FederationQuarantineReason, FederationState, federation_next_generation,
};
use crate::persist::PersistedState;
use crate::persist::federation_persist_image;
use crate::persist::{PersistFence, PersistFenceTarget};
use crate::state::sse_broadcast::PersistDispatch;
use crate::state::{AppState, PersistRequest, StateInner, normalize_local_user_facing_path};
use crate::wire::{ApiError, ApiErrorKind};
use anyhow::Result;
use axum::http::StatusCode;
use serde_json::Value;
use std::fs;
use std::time::Duration;

/// Who is configuring federation: the local operator route, whose satellite
/// changes must name the version they were read at, or a domain caller.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FederationSettingsFence {
    Operator,
    Domain,
}

/// Facts about this host that a federation mutation may guard on, read under
/// the same state lock as the candidate it installs.
pub(crate) struct FederationMutationContext<'a> {
    // Borrow the same locked owner; never snapshot a second native roster.
    pub(crate) native_state: &'a StateInner,
    /// The central of each local session's domain mailbox binding.
    bound_centrals: Vec<FederationHostIdentity>,
}

impl<'a> FederationMutationContext<'a> {
    pub(crate) fn locked(inner: &'a StateInner) -> Self {
        Self {
            native_state: inner,
            bound_centrals: inner
                .sessions
                .iter()
                .filter_map(|record| record.mailbox_binding())
                .map(|binding| binding.central.clone())
                .collect(),
        }
    }

    fn bound_to(&self, central: &FederationHostIdentity) -> usize {
        self.bound_centrals
            .iter()
            .filter(|bound| *bound == central)
            .count()
    }
}

/// Applies `settings` to the candidate domain under the mutation's lock, in
/// order: the version fence; the role and central validation; a stale central
/// (older than the bound one or a retained peer record of it); a satellite's
/// sessions bound to its current central; the participant directory; peers
/// enrolled under another central; unresolved placements. A change
/// invalidates every link and verification.
fn apply_federation_settings(
    domain: &mut FederationState,
    current: &mut FederationSettings,
    context: &FederationMutationContext,
    settings: FederationSettings,
    expected_version: Option<u64>,
    fence: FederationSettingsFence,
) -> Result<(), ApiError> {
    let satellite_change =
        current.role == FederationRole::Satellite || settings.role == FederationRole::Satellite;
    match expected_version {
        None if fence == FederationSettingsFence::Operator && satellite_change => {
            return Err(ApiError::bad_request(
                "a satellite configuration names the expectedVersion it was read at",
            )
            .with_kind(ApiErrorKind::FederationExpectedVersionRequired));
        }
        Some(version) if version != domain.version => {
            return Err(ApiError::conflict(format!(
                "federation settings changed since version {version} (now {}); read them again",
                domain.version
            ))
            .with_kind(ApiErrorKind::FederationVersionConflict));
        }
        _ => {}
    }
    let local = domain
        .local
        .as_ref()
        .ok_or_else(|| ApiError::conflict(FEDERATION_STALE_AUTHORITY))?;
    settings
        .validate(local)
        .map_err(|error| error.with_kind(ApiErrorKind::FederationInvalidBinding))?;
    let replaces = current.role != settings.role || current.central != settings.central;
    if let (FederationRole::Satellite, Some(next)) = (settings.role, settings.central.as_ref()) {
        // Stale against the highest generation of that central this host
        // knows: the current binding, or any retained peer record of it,
        // revoked included.
        let known = [
            current
                .central
                .as_ref()
                .filter(|bound| {
                    current.role == FederationRole::Satellite && bound.host_id == next.host_id
                })
                .map(|bound| bound.host_generation),
            domain
                .peers
                .get(&next.host_id)
                .map(|peer| peer.identity.host_generation),
        ]
        .into_iter()
        .flatten()
        .max();
        if let Some(known) = known.filter(|known| next.host_generation < *known) {
            return Err(ApiError::conflict(format!(
                "central identity generation {} is older than generation {known} this host already knows",
                next.host_generation
            ))
            .with_kind(ApiErrorKind::FederationCentralStale));
        }
    }
    if let (FederationRole::Satellite, Some(bound)) = (current.role, current.central.as_ref()) {
        let sessions = context.bound_to(bound);
        if replaces && sessions > 0 {
            return Err(ApiError::conflict(format!(
                "{sessions} local session(s) hold a domain mailbox binding to the current central; \
                 delete or retire them before replacing the role or the central (no unbind \
                 workflow exists yet)"
            ))
            .with_kind(ApiErrorKind::FederationBoundSessions));
        }
    }
    if !domain.mailbox_directory.is_empty() && replaces {
        return Err(ApiError::conflict(
            "a participant directory requires explicit authority migration before role replacement",
        ));
    }
    if settings.role == FederationRole::Satellite
        && domain.peers.values().any(|peer| {
            peer.membership != FederationMembershipState::Revoked
                && settings.central.as_ref() != Some(&peer.identity)
        })
    {
        return Err(ApiError::conflict(
            "revoke incompatible peers before changing the central binding",
        )
        .with_kind(ApiErrorKind::FederationCentralMismatch));
    }
    if replaces
        && domain
            .placements
            .values()
            .any(|row| row.state != FederationPlacementState::Completed)
    {
        return Err(ApiError::conflict(
            "unresolved placements prevent federation role replacement",
        ));
    }
    if *current != settings {
        domain.links.clear();
        for peer in domain.peers.values_mut() {
            peer.record_generation = federation_next_generation(peer.record_generation)?;
            peer.transport_generation = federation_next_generation(peer.transport_generation)?;
            peer.verification = None;
            peer.requalification = None;
            if peer.membership != FederationMembershipState::Revoked {
                peer.membership = FederationMembershipState::Enrolled;
            }
        }
    }
    *current = settings;
    Ok(())
}

/// Local sessions holding a domain mailbox binding to `central`.
pub(crate) fn federation_bound_session_count(
    inner: &StateInner,
    central: &FederationHostIdentity,
) -> usize {
    inner
        .sessions
        .iter()
        .filter_map(|record| record.mailbox_binding())
        .filter(|binding| &binding.central == central)
        .count()
}

#[cfg_attr(not(test), allow(dead_code))]
impl AppState {
    /// Mutation visibility is conservative until this exact content is durable.
    /// Concurrent changes may supersede a receipt, never silently retarget it.
    pub(crate) fn mutate_federation<T>(
        &self,
        update: impl FnOnce(&mut FederationState, &mut FederationSettings) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.mutate_federation_inner(false, update)
    }

    fn mutate_federation_inner<T>(
        &self,
        reset_continuity: bool,
        update: impl FnOnce(&mut FederationState, &mut FederationSettings) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.mutate_federation_with_install_receipt(
            reset_continuity,
            update,
            |_| {},
            EngramBudgetClock::Real,
        )
    }

    // The receipt accounts for this exact in-memory installation even when
    // dispatch or its durability fence fails. It grants no current authority.
    // The callback may only capture the value, never perform IO or take locks.
    pub(crate) fn mutate_federation_with_install_receipt<T>(
        &self,
        reset_continuity: bool,
        update: impl FnOnce(&mut FederationState, &mut FederationSettings) -> Result<T, ApiError>,
        on_install: impl FnOnce(&T),
        clock: EngramBudgetClock,
    ) -> Result<T, ApiError> {
        self.mutate_federation_core(
            reset_continuity,
            |domain, settings, _| update(domain, settings),
            on_install,
            clock,
        )
    }

    // The one federation mutation path. `update` also sees facts about this
    // host read under the same state lock as the candidate, so a guard on
    // them cannot race a concurrent change.
    pub(crate) fn mutate_federation_core<T>(
        &self,
        reset_continuity: bool,
        update: impl FnOnce(
            &mut FederationState,
            &mut FederationSettings,
            &FederationMutationContext,
        ) -> Result<T, ApiError>,
        on_install: impl FnOnce(&T),
        clock: EngramBudgetClock,
    ) -> Result<T, ApiError> {
        self.mutate_federation_core_on_link(None, reset_continuity, update, on_install, clock)
    }

    // The lease is held only while installing the candidate, never while
    // waiting for durability. Preserve the established link -> state order.
    pub(crate) fn mutate_federation_core_on_link<T>(
        &self,
        lease: Option<&FederationLinkLease>,
        reset_continuity: bool,
        update: impl FnOnce(
            &mut FederationState,
            &mut FederationSettings,
            &FederationMutationContext,
        ) -> Result<T, ApiError>,
        on_install: impl FnOnce(&T),
        clock: EngramBudgetClock,
    ) -> Result<T, ApiError> {
        self.mutate_federation_core_on_link_with_budget(
            lease,
            reset_continuity,
            update,
            on_install,
            clock,
            Duration::from_secs(5),
        )
    }

    pub(crate) fn mutate_federation_core_on_link_with_budget<T>(
        &self,
        lease: Option<&FederationLinkLease>,
        reset_continuity: bool,
        update: impl FnOnce(
            &mut FederationState,
            &mut FederationSettings,
            &FederationMutationContext,
        ) -> Result<T, ApiError>,
        on_install: impl FnOnce(&T),
        clock: EngramBudgetClock,
        budget: Duration,
    ) -> Result<T, ApiError> {
        self.mutate_federation_core_with_replay(
            lease,
            reset_continuity,
            update,
            on_install,
            clock,
            budget,
            false,
        )
    }

    // Permission issuance may discover a concurrent exact replay under this
    // same owner. Only these callers opt out of an unchanged installation;
    // ordinary federation mutations retain their version/persistence behavior.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn mutate_federation_permission<T>(
        &self,
        lease: Option<&FederationLinkLease>,
        update: impl FnOnce(
            &mut FederationState,
            &mut FederationSettings,
            &FederationMutationContext,
        ) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.mutate_federation_core_with_replay(
            lease,
            false,
            update,
            |_| {},
            EngramBudgetClock::Real,
            Duration::from_secs(5),
            true,
        )
    }

    fn mutate_federation_core_with_replay<T>(
        &self,
        lease: Option<&FederationLinkLease>,
        reset_continuity: bool,
        update: impl FnOnce(
            &mut FederationState,
            &mut FederationSettings,
            &FederationMutationContext,
        ) -> Result<T, ApiError>,
        on_install: impl FnOnce(&T),
        clock: EngramBudgetClock,
        budget: Duration,
        replay_unchanged: bool,
    ) -> Result<T, ApiError> {
        let install = || {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(lease) = lease {
                self.refresh_federation_transport_snapshot_locked(
                    &inner,
                    &lease.channel.transport_basis(),
                    &lease.incarnation,
                )?;
            }
            if inner.federation_continuity_lost && !reset_continuity {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            if !inner.federation_durable {
                return Err(ApiError::from_status(
                    StatusCode::LOCKED,
                    "federation persistence is settling; retry",
                ));
            }
            let context = FederationMutationContext::locked(&inner);
            let mut candidate = inner.federation.clone();
            let mut settings = inner.preferences.federation.clone();
            let value = update(&mut candidate, &mut settings, &context)?;
            settings.validate(
                candidate
                    .local
                    .as_ref()
                    .ok_or_else(|| ApiError::conflict(FEDERATION_STALE_AUTHORITY))?,
            )?;
            if replay_unchanged
                && candidate == *inner.federation
                && settings == inner.preferences.federation
            {
                return Ok((value, None));
            }
            candidate.version = federation_next_generation(candidate.version)?;
            candidate
                .validate()
                .map_err(|_| ApiError::bad_request("invalid federation transition"))?;
            *inner.federation = candidate;
            inner.preferences.federation = settings;
            inner.set_federation_durable(false, "mutation_install");
            on_install(&value);
            let image = federation_persist_image(&PersistedState::metadata_from_inner(&inner));
            let dispatch = if lease.is_some() {
                self.queue_federation_entrypoint_persistence()?
            } else {
                self.persist_internal_locked_with_dispatch(&inner)
                    .map_err(|_| {
                        ApiError::internal("federation persistence failed; admission remains held")
                    })?
            };
            Ok((value, Some((image, dispatch))))
        };
        let (value, persisted) = match lease {
            Some(lease) => lease.with_incarnation(install)?,
            None => install()?,
        };
        let Some((image, dispatch)) = persisted else {
            return Ok(value);
        };
        self.finish_federation_durability_with_budget(&image, dispatch, clock, budget)?;
        if reset_continuity {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if federation_persist_image(&PersistedState::metadata_from_inner(&inner)) != image {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            inner.federation_continuity_lost = false;
        }
        Ok(value)
    }

    pub(crate) fn finish_federation_durability_with_clock(
        &self,
        image: &Value,
        dispatch: PersistDispatch,
        clock: EngramBudgetClock,
    ) -> Result<(), ApiError> {
        self.finish_federation_durability_with_budget(
            image,
            dispatch,
            clock,
            Duration::from_secs(5),
        )
    }

    fn resolve_federation_durability_clock(&self, clock: EngramBudgetClock) -> EngramBudgetClock {
        #[cfg(not(test))]
        {
            clock
        }
        #[cfg(test)]
        {
            if matches!(clock, EngramBudgetClock::Scripted(_)) {
                return clock;
            }
            self.test_federation_durability_clock.clone()
        }
    }

    fn finish_federation_durability_with_budget(
        &self,
        image: &Value,
        dispatch: PersistDispatch,
        clock: EngramBudgetClock,
        budget: Duration,
    ) -> Result<(), ApiError> {
        let clock = self.resolve_federation_durability_clock(clock);
        // Metadata may commit while a hot session is deferred by the bounded
        // collector. Recovery ticks use this same composite target, so they
        // cannot clear an INSTALL hold before the exact native row commits.
        let target = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if federation_persist_image(&PersistedState::metadata_from_inner(&inner)) != *image {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            let sessions = inner
                .sessions
                .iter()
                .filter(|row| !row.hidden)
                .filter_map(|row| {
                    row.mailbox_binding()
                        .map(|binding| FederationNativeBindingFence {
                            binding: binding.clone(),
                            native_creation_id: row.federation_native_creation_id.clone(),
                            automatic: row.federation_mailbox_binding.is_none(),
                        })
                })
                .collect::<Vec<_>>();
            if sessions.is_empty() {
                PersistFenceTarget::Federation(image.clone())
            } else {
                PersistFenceTarget::FederationBindings(Box::new(FederationBindingsFence {
                    image: image.clone(),
                    sessions,
                }))
            }
        };
        if matches!(dispatch, PersistDispatch::BackgroundQueued) {
            let deadline = clock.now() + budget;
            let (fence, waiter) = PersistFence::new_with_clock(target, deadline, clock);
            reference_publication_observe!(
                "durability.send_fence",
                self.persist_tx.send(PersistRequest::Fence(Box::new(fence)))
            )
            .map_err(|_| {
                ApiError::internal("federation persistence unavailable; admission remains held")
            })?;
            waiter
                .wait_until(deadline)
                .ok_or_else(|| {
                    #[cfg(test)]
                    reference_publication_observe_error(
                        "durability.fence_deadline",
                        &"no fence receipt before existing deadline",
                    );
                    #[cfg(test)]
                    eprintln!(
                        "FEDERATION_DURABILITY_PROGRESS budget_ms={} {}",
                        budget.as_millis(),
                        waiter.progress().describe()
                    );
                    ApiError::internal("federation durability unresolved; admission remains held")
                })?
                .map_err(|error| {
                    #[cfg(test)]
                    reference_publication_observe_error("durability.fence_error", &error);
                    #[cfg(test)]
                    eprintln!(
                        "FEDERATION_DURABILITY_PROGRESS budget_ms={} {}",
                        budget.as_millis(),
                        waiter.progress().describe()
                    );
                    #[cfg(not(test))]
                    let _ = error;
                    ApiError::internal("federation durability failed; admission remains held")
                })?;
        } else if matches!(&target, PersistFenceTarget::FederationBindings(_)) {
            // The legacy synchronous fallback has already committed. Keep its
            // row proof exact as well; never mark a quarantined row durable.
            let connection = reference_publication_observe!(
                "durability.open_readback",
                rusqlite::Connection::open(self.persistence_path.as_path())
            )
            .map_err(|_| ApiError::internal("binding durability readback unavailable"))?;
            if !reference_publication_observe!(
                "durability.readback",
                target.is_already_durable(&connection)
            )
            .map_err(|_| ApiError::internal("binding durability readback failed"))?
            {
                return Err(ApiError::internal(
                    "binding durability unresolved; admission remains held",
                ));
            }
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if federation_persist_image(&PersistedState::metadata_from_inner(&inner)) != *image {
            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
        }
        let restored = !inner.federation_durable;
        inner.set_federation_durable(true, "durability_finished");
        if restored {
            self.publish_session_waits_for_remote_test_run_owners_locked(&inner);
        }
        self.federation_executor_wake_signal.kick();
        Ok(())
    }

    /// An unresolved prior write can be re-confirmed; no new placement or
    /// version is minted while recovering its exact durability disposition.
    pub(crate) fn reconcile_federation_durability(&self) -> Result<(), ApiError> {
        self.reconcile_federation_durability_with_clock(EngramBudgetClock::Real)
    }

    // Tests supply the existing scripted clock only for controlled success.
    // Production recovery always uses the real clock and unchanged deadline.
    pub(crate) fn reconcile_federation_durability_with_clock(
        &self,
        clock: EngramBudgetClock,
    ) -> Result<(), ApiError> {
        let (image, dispatch) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let image = federation_persist_image(&PersistedState::metadata_from_inner(&inner));
            let dispatch = reference_publication_observe!(
                "durability.reconcile_dispatch",
                self.persist_internal_locked_with_dispatch(&inner)
            )
            .map_err(|_| {
                ApiError::internal("federation persistence failed; admission remains held")
            })?;
            (image, dispatch)
        };
        self.finish_federation_durability_with_clock(&image, dispatch, clock)
    }

    pub(crate) fn configure_federation(
        &self,
        settings: FederationSettings,
    ) -> Result<(), ApiError> {
        self.configure_federation_fenced(settings, None, FederationSettingsFence::Domain)
    }

    /// The domain configuration path, as the operator route and domain
    /// callers share it. For the operator, a change from or to the satellite
    /// role is fenced on the domain version the operator read; any change
    /// that names a version is fenced on it.
    pub(crate) fn configure_federation_fenced(
        &self,
        settings: FederationSettings,
        expected_version: Option<u64>,
        fence: FederationSettingsFence,
    ) -> Result<(), ApiError> {
        self.mutate_federation_core(
            false,
            |domain, current, context| {
                apply_federation_settings(
                    domain,
                    current,
                    context,
                    settings,
                    expected_version,
                    fence,
                )
            },
            |_| {},
            EngramBudgetClock::Real,
        )
    }

    /// Explicit local continuity reset, never an automatic clone takeover.
    /// Existing placements remain retained; every peer must re-enroll.
    pub(crate) fn reset_federation_continuity(
        &self,
        expected: &FederationHostIdentity,
    ) -> Result<(), ApiError> {
        let binding = normalize_local_user_facing_path(
            &fs::canonicalize(self.persistence_path.as_path())
                .map_err(|_| ApiError::internal("federation store is unavailable"))?
                .to_string_lossy(),
        );
        self.mutate_federation_inner(true, |domain, settings| {
            if domain.local.as_ref() != Some(expected) {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            let mut local = expected.clone();
            local.host_generation = federation_next_generation(local.host_generation)?;
            domain.local = Some(local.clone());
            domain
                .admission_quarantine
                .get_or_insert(FederationQuarantineReason::DeclaredRestore);
            domain.store_binding = binding;
            domain.links.clear();
            for peer in domain.peers.values_mut() {
                peer.record_generation = federation_next_generation(peer.record_generation)?;
                peer.transport_generation = federation_next_generation(peer.transport_generation)?;
                peer.membership = FederationMembershipState::Revoked;
                peer.verification = None;
                peer.requalification = None;
            }
            if settings.role == FederationRole::Central {
                settings.central = Some(local);
            }
            Ok(())
        })
    }
}
