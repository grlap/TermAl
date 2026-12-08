// Owns automatic native-root discovery and mailbox-only binding admission.
// Does not activate peers, reserve executor capacity, or move mailbox history.

use crate::api::run_blocking_api;
use crate::engram_budget::EngramBudgetClock;
use crate::engram_host_adapter::sha256_hex;
use crate::federation_entrypoints_protocol::FederationBindingInstallIntent;
use crate::federation_identity::{
    FEDERATION_STALE_AUTHORITY, FederationHostIdentity, FederationMembershipState,
    FederationPeerSnapshot, FederationRole, FederationSettings,
};
use crate::federation_link::{FederationLinkLease, federation_stale_link};
use crate::federation_mailbox::alias::{FederationMailboxAlias, FederationMailboxAliasBasis};
use crate::federation_mailbox::identity::federation_mailbox_remote_in_domain;
use crate::federation_mailbox::protocol::{
    FederationMailboxActor, FederationMailboxBinding, FederationMailboxOperation,
    FederationMailboxParticipant, federation_mailbox_root_locked, federation_mailbox_unavailable,
};
use crate::federation_placement::{
    FederationPlacementState, federation_mailbox_placement_authority,
};
use crate::federation_registry::FederationState;
use crate::federation_rpc::{FederationRpcRoute, federation_transport_unavailable};
use crate::federation_runtime::FederationPeerHandle;
use crate::state::AppState;
use crate::wire::ApiError;
use anyhow::Result;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) fn federation_participation_qualified(
    domain: &FederationState,
    settings: &FederationSettings,
    current: &FederationPeerSnapshot,
    incarnation: &str,
) -> Result<(), ApiError> {
    let qualified = settings.enabled
        && settings.role == FederationRole::Central
        && domain.admission_quarantine.is_none()
        && domain.local.as_ref() == Some(&current.local)
        && settings.central.as_ref() == Some(&current.central)
        && domain.links.get(&current.peer.host_id).map(String::as_str) == Some(incarnation)
        && domain.peers.get(&current.peer.host_id).is_some_and(|peer| {
            peer.record_generation == current.record_generation
                && peer.identity == current.peer
                && peer.enrollment_generation == current.enrollment_generation
                && peer.transport_generation == current.transport_generation
                && peer.endpoint == current.endpoint
                && peer.pair_capability_ref == current.pair_capability_ref
                && peer.membership != FederationMembershipState::Revoked
        });
    if qualified {
        Ok(())
    } else {
        Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(
    tag = "operation",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum FederationParticipationCommand {
    Catalog {
        after: Option<String>,
    },
    Describe {
        native_session_id: String,
    },
    Discover {
        cursor: Option<FederationDiscoveryCursor>,
    },
    Ensure {
        native_session_id: String,
        native_creation_id: String,
        directory: bool,
    },
    Install {
        binding: FederationMailboxBinding,
        native_creation_id: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationParticipationRoot {
    pub(crate) session_id: String,
    pub(crate) native_creation_id: String,
    pub(crate) binding: Option<FederationMailboxBinding>,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    pub(crate) automatic: bool,
    #[serde(default)]
    pub(crate) catalog_after: Option<String>,
}

// Forward-compatible opt-in query (already MAC-bound in the signed URI).
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FederationParticipationQuery {
    #[serde(default)]
    pub(crate) include_role: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationParticipationCatalog {
    pub(crate) host: FederationHostIdentity,
    pub(crate) central: FederationHostIdentity,
    pub(crate) link_incarnation: String,
    pub(crate) roots: Vec<FederationParticipationRoot>,
    pub(crate) next: Option<String>,
    /// Set to `Some(true)` only when this catalog answered an opted-in
    /// `includeRole=true` request, so Central distinguishes an authoritative
    /// empty role from an older satellite that ignored the query parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) roles_included: Option<bool>,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationDiscoveryCursor {
    pub(crate) host: Option<String>,
    pub(crate) after: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationDiscoveryStep {
    pub(crate) central: FederationHostIdentity,
    pub(crate) next: Option<FederationDiscoveryCursor>,
    pub(crate) unavailable: Option<FederationMailboxUnavailableHost>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationMailboxUnavailableHost {
    pub(crate) host_id: String,
    pub(crate) host_name: String,
    pub(crate) reason: String,
    pub(crate) status: u16,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationMailboxDirectorySnapshot {
    pub(crate) participants: Vec<FederationMailboxParticipant>,
    #[serde(default)]
    pub(crate) unavailable_hosts: Vec<FederationMailboxUnavailableHost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) alias_basis: Option<FederationMailboxAliasBasis>,
}

pub(crate) fn federation_directory_alias_available(
    reference: &str,
    unavailable: &[FederationMailboxUnavailableHost],
    basis: Option<&FederationMailboxAliasBasis>,
) -> bool {
    if reference.starts_with("domain-session-") || reference.starts_with("session-") {
        return true;
    }
    match FederationMailboxAlias::parse(reference, basis) {
        Ok(FederationMailboxAlias::Name(_) | FederationMailboxAlias::Legacy(_)) => {
            unavailable.is_empty()
        }
        Ok(FederationMailboxAlias::Host(host, _)) => unavailable.iter().all(|row| {
            !row.host_id.is_empty()
                && !host.eq_ignore_ascii_case(&row.host_id)
                && !host.eq_ignore_ascii_case(&row.host_name)
        }),
        Ok(FederationMailboxAlias::HostNative { host, .. }) => unavailable.iter().all(|row| {
            !row.host_id.is_empty() && Uuid::parse_str(&row.host_id).is_ok_and(|id| id != host)
        }),
        Err(_) => false,
    }
}

pub(crate) fn federation_directory_incomplete() -> FederationMailboxUnavailableHost {
    FederationMailboxUnavailableHost {
        host_id: String::new(),
        host_name: "Directory".into(),
        reason: "additional mailbox participants remain undiscovered; read the directory again"
            .into(),
        status: 503,
    }
}

impl AppState {
    // Native ids remain local-host locators. They never select a same-named
    // session on another host or fall through to a display alias.
    pub(crate) fn automatic_local_mailbox_target(&self, target: &str) -> Result<String, ApiError> {
        if !target.starts_with("session-") {
            return Ok(target.to_owned());
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let root = federation_mailbox_root_locked(&inner, target)?;
        root.mailbox_binding()
            .map(|binding| binding.participant_key())
            .ok_or_else(|| ApiError::conflict("local native mailbox participant is not qualified"))
    }

    fn automatic_mailbox_role(&self, session: &str) -> Result<FederationRole, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let role = if inner.preferences.federation.enabled {
            inner.preferences.federation.role.clone()
        } else {
            FederationRole::Standalone
        };
        if role != FederationRole::Standalone
            && federation_mailbox_root_locked(&inner, session).is_err()
        {
            return Ok(FederationRole::Standalone);
        }
        Ok(role)
    }

    pub(crate) async fn ensure_automatic_mailbox_participation(
        &self,
        session: &str,
        directory: bool,
    ) -> Result<Vec<FederationMailboxUnavailableHost>, ApiError> {
        match self.automatic_mailbox_role(session)? {
            FederationRole::Standalone => Ok(Vec::new()),
            FederationRole::Central => {
                let worker = self.clone();
                let native = session.to_owned();
                run_blocking_api(move || {
                    worker.join_federation_mailbox_session_with_history(&native, true)
                })
                .await?;
                if directory {
                    self.discover_automatic_mailbox_roots().await
                } else {
                    Ok(Vec::new())
                }
            }
            FederationRole::Satellite => {
                let (central, creation, bound, automatic) = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    let root = federation_mailbox_root_locked(&inner, session)?;
                    (
                        inner
                            .preferences
                            .federation
                            .central
                            .clone()
                            .ok_or_else(federation_stale_link)?,
                        root.federation_native_creation_id.clone(),
                        root.mailbox_binding().is_some(),
                        root.federation_automatic_mailbox_binding.is_some(),
                    )
                };
                if bound && !automatic && !directory {
                    return Ok(Vec::new());
                }
                let handle = self
                    .federation_peer_handle(&central.host_id)
                    .ok_or_else(federation_transport_unavailable)?;
                let lease = handle
                    .channel
                    .current_lease()
                    .map_err(|_| federation_mailbox_unavailable())?;
                if !bound || automatic {
                    let participant: FederationMailboxParticipant = handle
                        .rpc
                        .request(FederationRpcRoute::Participation(
                            lease.clone(),
                            FederationParticipationCommand::Ensure {
                                native_session_id: session.to_owned(),
                                native_creation_id: creation.clone(),
                                directory: false,
                            },
                        ))
                        .await?;
                    lease.with_current(self, |inner, current| {
                        let root = federation_mailbox_root_locked(inner, session)?;
                        if root.federation_native_creation_id != creation
                            || participant.binding.central != current.central
                            || participant.binding.identity.host_id != current.local.host_id
                            || participant.binding.identity.session_id != session
                            || root.mailbox_binding() != Some(&participant.binding)
                        {
                            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                        }
                        Ok(())
                    })?;
                }
                let mut unavailable = Vec::new();
                if directory {
                    let mut cursor = None;
                    let mut finished = false;
                    for _ in 0..32768 {
                        let step: FederationDiscoveryStep = handle
                            .rpc
                            .request(FederationRpcRoute::Participation(
                                lease.clone(),
                                FederationParticipationCommand::Discover {
                                    cursor: cursor.clone(),
                                },
                            ))
                            .await?;
                        if step.central != central || step.next.is_some() && step.next == cursor {
                            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                        }
                        if let Some(error) = step.unavailable {
                            unavailable.push(error);
                        }
                        cursor = step.next;
                        if cursor.is_none() {
                            finished = true;
                            break;
                        }
                    }
                    if !finished {
                        unavailable.push(federation_directory_incomplete());
                    }
                    lease.with_current(self, |inner, _| {
                        let root = federation_mailbox_root_locked(inner, session)?;
                        if root.federation_native_creation_id != creation
                            || root.mailbox_binding().is_none()
                        {
                            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                        }
                        Ok(())
                    })?;
                }
                Ok(unavailable)
            }
        }
    }

    async fn discover_automatic_mailbox_roots(
        &self,
    ) -> Result<Vec<FederationMailboxUnavailableHost>, ApiError> {
        let mut cursor = None;
        let mut unavailable = Vec::new();
        for _ in 0..32768 {
            let step = self.automatic_discovery_step(cursor.clone()).await?;
            if step.next.is_some() && step.next == cursor {
                return Err(ApiError::conflict(
                    "mailbox discovery cursor did not advance",
                ));
            }
            if let Some(error) = step.unavailable {
                unavailable.push(error);
            }
            cursor = step.next;
            if cursor.is_none() {
                return Ok(unavailable);
            }
        }
        unavailable.push(federation_directory_incomplete());
        Ok(unavailable)
    }

    pub(crate) async fn mailbox_directory_snapshot(
        &self,
        session: &str,
    ) -> Result<FederationMailboxDirectorySnapshot, ApiError> {
        self.mailbox_directory_snapshot_with_role(session, false)
            .await
    }

    pub(crate) async fn mailbox_directory_snapshot_with_role(
        &self,
        session: &str,
        include_role: bool,
    ) -> Result<FederationMailboxDirectorySnapshot, ApiError> {
        let unavailable_hosts = self
            .ensure_automatic_mailbox_participation(session, true)
            .await
            .map_err(|error| self.federation_mailbox_directory_refusal(session, error))?;
        // Single await site so debug async futures do not duplicate the
        // `dispatch_federation_mailbox_operation_with_alias_basis` frame.
        // Older Centrals reject unknown `includeRole` on `/federation/v1/mailbox`
        // with 400 Bad Request; fall back once to the legacy directory query.
        let mut request_role = include_role;
        let (mut participants, _, mut alias_basis): (Vec<FederationMailboxParticipant>, _, _) = loop {
            match Box::pin(self.dispatch_federation_mailbox_operation_with_alias_basis(
                session,
                FederationMailboxOperation::Directory {
                    alias_basis: true,
                    include_role: request_role,
                },
                None,
            ))
            .await
            {
                Ok(result) => break result,
                Err(error) if request_role && error.status == StatusCode::BAD_REQUEST => {
                    request_role = false;
                }
                Err(error) => return Err(self.federation_mailbox_directory_refusal(session, error)),
            }
        };
        if !request_role {
            for participant in &mut participants {
                participant.strip_role_metadata();
            }
        }
        participants.retain(|row| {
            !unavailable_hosts
                .iter()
                .any(|host| host.host_id == row.binding.identity.host_id)
        });
        if let Some(basis) = &mut alias_basis {
            basis.complete &= unavailable_hosts.is_empty();
        }
        Ok(FederationMailboxDirectorySnapshot {
            participants,
            unavailable_hosts,
            alias_basis,
        })
    }

    pub(crate) async fn admit_automatic_mailbox_root(
        &self,
        handle: &FederationPeerHandle,
        lease: &FederationLinkLease,
        mut root: FederationParticipationRoot,
        roles_included: bool,
    ) -> Result<FederationMailboxParticipant, ApiError> {
        let current = lease.with_current(self, |inner, current| {
            federation_participation_qualified(
                &inner.federation,
                &inner.preferences.federation,
                current,
                &lease.incarnation,
            )?;
            if current.membership == FederationMembershipState::Draining && root.binding.is_none() {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            Ok(current.clone())
        })?;
        if let Some(binding) = root.binding.as_ref() {
            binding.validate()?;
            if binding.identity.session_id != root.session_id {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            // An existing binding is never replaced or promoted to a new principal.
            let valid = lease.with_current(self, |inner, peer| {
                if !federation_mailbox_remote_in_domain(
                    &inner.federation,
                    &inner.preferences.federation,
                    peer,
                    binding,
                ) {
                    return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                }
                for placement in inner
                    .federation
                    .placements
                    .values()
                    .filter(|placement| placement.identity == binding.identity)
                {
                    if inner
                        .federation
                        .binding_install_intents
                        .get(&placement.admission_key)
                        .is_some_and(|intent| intent.native_creation_id != root.native_creation_id)
                    {
                        return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                    }
                }
                Ok(())
            });
            if let Err(error) = valid {
                if !root.automatic
                    || binding.central != current.central
                    || binding.identity.host_id != current.peer.host_id
                {
                    return Err(error);
                }
                // Only an automatic routing record may be superseded. An
                // explicit execution binding is never adopted or replaced.
                root.binding = None;
            }
        }
        if root.binding.is_none() {
            let worker = self.clone();
            let observed = lease.clone();
            let peer = current.clone();
            let native = root.session_id.clone();
            let creation = root.native_creation_id.clone();
            let has_stale = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner.federation.placements.values().any(|placement| {
                    placement.mailbox_only
                        && placement.identity.host_id == peer.peer.host_id
                        && placement.identity.session_id == native
                        && placement.state != FederationPlacementState::Completed
                        && (!federation_mailbox_placement_authority(
                            &inner.federation,
                            &inner.preferences.federation,
                            placement,
                        ) || placement.peer.enrollment_generation != peer.enrollment_generation
                            || inner
                                .federation
                                .binding_install_intents
                                .get(&placement.admission_key)
                                .is_some_and(|intent| intent.native_creation_id != creation))
                })
            };
            if has_stale {
                run_blocking_api(move || {
                    worker.mutate_federation_core_on_link(
                        Some(&observed),
                        false,
                        |domain, settings, _| {
                            federation_participation_qualified(
                                domain,
                                settings,
                                &peer,
                                &observed.incarnation,
                            )?;
                            let retired: Vec<_> = domain
                                .placements
                                .values()
                                .filter(|placement| {
                                    placement.mailbox_only
                                        && placement.identity.host_id == peer.peer.host_id
                                        && placement.identity.session_id == native
                                        && placement.state != FederationPlacementState::Completed
                                        && (!federation_mailbox_placement_authority(
                                            domain, settings, placement,
                                        ) || placement.peer.enrollment_generation
                                            != peer.enrollment_generation
                                            || domain
                                                .binding_install_intents
                                                .get(&placement.admission_key)
                                                .is_some_and(|intent| {
                                                    intent.native_creation_id != creation
                                                }))
                                })
                                .map(|placement| placement.identity.clone())
                                .collect();
                            for placement in domain
                                .placements
                                .values_mut()
                                .filter(|placement| retired.contains(&placement.identity))
                            {
                                placement.state = FederationPlacementState::Completed;
                            }
                            domain
                                .mailbox_directory
                                .retain(|_, row| !retired.contains(&row.binding.identity));
                            Ok(())
                        },
                        |_| {},
                        EngramBudgetClock::Real,
                    )
                })
                .await?;
            }
        }
        let effective_role = if roles_included {
            if let Some(role) = root.role.as_deref() {
                if crate::session_config::normalize_session_role(role)
                    .ok()
                    .flatten()
                    .as_deref()
                    != Some(role)
                {
                    return Err(ApiError::bad_request(
                        "invalid mailbox participant directory entry",
                    ));
                }
            }
            root.role.clone()
        } else {
            None
        };
        let expected_role_authoritative = roles_included.then_some(true);
        if let Some(binding) = root.binding.as_ref() {
            let existing = lease.with_current(self, |inner, _| {
                Ok(inner
                    .federation
                    .mailbox_directory
                    .get(&binding.participant_key())
                    .filter(|row| {
                        row.binding == *binding
                            && row.name == root.name
                            && row.role == effective_role
                            && row.role_authoritative == expected_role_authoritative
                    })
                    .cloned())
            })?;
            if let Some(participant) = existing {
                return Ok(participant);
            }
            let worker = self.clone();
            let observed = lease.clone();
            let actor = FederationMailboxActor {
                binding: binding.clone(),
                name: root.name.clone(),
            };
            let role = effective_role;
            return run_blocking_api(move || {
                let peer = observed.with_current(&worker, |_, peer| Ok(peer.clone()))?;
                worker.register_federation_mailbox_actor_with_role(
                    &peer,
                    &actor,
                    Some((role, roles_included)),
                )
            })
            .await;
        }
        // A committed reservation can outlive an interrupted INSTALL. Its
        // migrated authority, rather than the new transport's admission key,
        // decides whether the same native root can finish that installation.
        let retained = lease.with_current(self, |inner, peer| {
            federation_participation_qualified(
                &inner.federation,
                &inner.preferences.federation,
                peer,
                &lease.incarnation,
            )?;
            for placement in inner.federation.placements.values().filter(|placement| {
                placement.mailbox_only
                    && placement.state != FederationPlacementState::Completed
                    && placement.identity.host_id == peer.peer.host_id
                    && placement.identity.session_id == root.session_id
                    && federation_mailbox_placement_authority(
                        &inner.federation,
                        &inner.preferences.federation,
                        placement,
                    )
            }) {
                let Some(intent) = inner
                    .federation
                    .binding_install_intents
                    .get(&placement.admission_key)
                else {
                    continue;
                };
                if intent.native_creation_id == root.native_creation_id
                    && intent.binding.central == peer.central
                    && intent.binding.identity == placement.identity
                    && intent.binding.placement_generation == placement.placement_generation
                    && intent.peer_enrollment_generation == peer.enrollment_generation
                    && intent.configuration_basis == peer.configuration_basis()
                    && intent.execution_basis == placement.execution_basis
                {
                    intent.validate()?;
                    return Ok(Some(intent.binding.clone()));
                }
            }
            Ok(None)
        })?;
        let binding = if let Some(binding) = retained {
            binding
        } else {
            let key = format!(
                "mailbox-auto-{}",
                sha256_hex(
                    &serde_json::to_vec(&(
                        &current.central,
                        &current.peer,
                        current.enrollment_generation,
                        current.transport_generation,
                        current.record_generation,
                        &lease.incarnation,
                        &root.session_id,
                        &root.native_creation_id,
                    ))
                    .expect("native authority serializes")
                )
            );
            let worker = self.clone();
            let observed = lease.clone();
            let native = root.session_id.clone();
            let creation = root.native_creation_id.clone();
            run_blocking_api(move || {
                worker.reserve_federation_placement_kind(
                    &current,
                    key.clone(),
                    native,
                    0,
                    0,
                    Some(&observed),
                    true,
                    |domain, settings, placement| {
                        federation_participation_qualified(
                            domain,
                            settings,
                            &current,
                            &observed.incarnation,
                        )?;
                        if !federation_mailbox_placement_authority(domain, settings, placement)
                            || !placement.mailbox_only
                            || placement.state == FederationPlacementState::Completed
                        {
                            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                        }
                        let binding = FederationMailboxBinding {
                            central: current.central.clone(),
                            identity: placement.identity.clone(),
                            placement_generation: placement.placement_generation,
                        };
                        let intent = FederationBindingInstallIntent {
                            operation_key: key.clone(),
                            native_creation_id: creation,
                            binding: binding.clone(),
                            admission_key: key.clone(),
                            execution_basis: placement.execution_basis.clone(),
                            peer_enrollment_generation: current.enrollment_generation,
                            peer_verification_basis: placement.execution_basis.clone(),
                            configuration_basis: current.configuration_basis(),
                        };
                        intent.validate()?;
                        if domain
                            .binding_install_intents
                            .get(&key)
                            .is_some_and(|prior| prior != &intent)
                        {
                            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                        }
                        domain.binding_install_intents.insert(key, intent);
                        Ok(binding)
                    },
                )
            })
            .await?
        };
        lease
            .channel
            .control
            .observe("mailboxParticipationReserved", 0);
        let actor: FederationMailboxActor = handle
            .rpc
            .request(FederationRpcRoute::Participation(
                lease.clone(),
                FederationParticipationCommand::Install {
                    binding: binding.clone(),
                    native_creation_id: root.native_creation_id,
                },
            ))
            .await?;
        if actor.binding != binding {
            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
        }
        let worker = self.clone();
        let observed = lease.clone();
        let role = effective_role;
        let participant = run_blocking_api(move || {
            let peer = observed.with_current(&worker, |_, peer| Ok(peer.clone()))?;
            worker.register_federation_mailbox_actor_with_role(
                &peer,
                &actor,
                Some((role, roles_included)),
            )
        })
        .await?;
        lease.with_current(self, |inner, peer| {
            if participant.binding != binding
                || participant.session_id != binding.participant_key()
                || !federation_mailbox_remote_in_domain(
                    &inner.federation,
                    &inner.preferences.federation,
                    peer,
                    &binding,
                )
                || inner
                    .federation
                    .mailbox_directory
                    .get(&participant.session_id)
                    != Some(&participant)
            {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            Ok(participant)
        })
    }
}
