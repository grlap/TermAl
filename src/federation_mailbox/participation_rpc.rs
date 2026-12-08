// Pair-authenticated bounded discovery and routing-only installation.
// Each request owns at most one admission; no nested full-domain sweep.

use crate::api::run_blocking_api;
use crate::federation_entrypoints_protocol::{
    federation_binding_unknown_outcome, federation_entrypoint_peer,
    federation_validate_binding_install,
};
use crate::federation_identity::{FEDERATION_STALE_AUTHORITY, FederationRole};
use crate::federation_link::federation_stale_link;
use crate::federation_listener::FederationAuthenticatedPeer;
use crate::federation_mailbox::catalog::{
    federation_catalog_root, federation_native_catalog_locked,
};
use crate::federation_mailbox::participation::{
    FederationParticipationCatalog, FederationParticipationCommand, FederationParticipationQuery,
    federation_participation_qualified,
};
use crate::federation_mailbox::protocol::{
    FederationMailboxActor, federation_mailbox_display_name, federation_mailbox_root_locked,
};
use crate::federation_rpc::{FederationRpcRoute, federation_transport_unavailable};
use crate::output_encoding::Json;
use crate::wire::ApiError;
use anyhow::Result;
use axum::extract::Query;
use serde_json::Value;

pub(crate) async fn serve_federation_participation(
    axum::Extension(peer): axum::Extension<FederationAuthenticatedPeer>,
    Query(query): Query<FederationParticipationQuery>,
    Json(command): Json<FederationParticipationCommand>,
) -> Result<Json<Value>, ApiError> {
    let include_role = query.include_role;
    let lease = peer.lease.ok_or_else(federation_stale_link)?;
    let app = lease
        .channel
        .app
        .clone()
        .ok_or_else(federation_transport_unavailable)?;
    let permit = peer
        .mailbox_permit
        .ok_or_else(federation_transport_unavailable)?;
    match command {
        FederationParticipationCommand::Catalog { after } => {
            run_blocking_api(move || {
                let _permit = permit;
                lease.with_current(&app, |inner, current| {
                    if current.local_role != FederationRole::Satellite
                        || inner.federation.admission_quarantine.is_some()
                    {
                        return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                    }
                    let mut catalog = federation_native_catalog_locked(
                        inner,
                        after.as_deref(),
                        current.local.clone(),
                        current.central.clone(),
                        lease.incarnation.clone(),
                    )?;
                    if include_role {
                        catalog.roles_included = Some(true);
                    } else {
                        for root in &mut catalog.roots {
                            root.role = None;
                        }
                    }
                    serde_json::to_value(catalog)
                        .map(Json)
                        .map_err(|_| ApiError::internal("mailbox catalog encoding failed"))
                })
            })
            .await
        }
        FederationParticipationCommand::Describe { native_session_id } => {
            run_blocking_api(move || {
                let _permit = permit;
                lease.with_current(&app, |inner, current| {
                    if current.local_role != FederationRole::Satellite
                        || inner.federation.admission_quarantine.is_some()
                    {
                        return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
                    }
                    let root = federation_mailbox_root_locked(inner, &native_session_id)?;
                    let mut catalog_root = federation_catalog_root(root);
                    if !include_role {
                        catalog_root.role = None;
                    }
                    serde_json::to_value(FederationParticipationCatalog {
                        host: current.local.clone(),
                        central: current.central.clone(),
                        link_incarnation: lease.incarnation.clone(),
                        roots: vec![catalog_root],
                        next: None,
                        roles_included: include_role.then_some(true),
                    })
                    .map(Json)
                    .map_err(|_| ApiError::internal("native root encoding failed"))
                })
            })
            .await
        }
        FederationParticipationCommand::Discover { cursor } => {
            lease.with_current(&app, |inner, current| {
                federation_participation_qualified(
                    &inner.federation,
                    &inner.preferences.federation,
                    current,
                    &lease.incarnation,
                )
            })?;
            let step = app.automatic_discovery_step(cursor).await?;
            lease.with_current(&app, |inner, current| {
                federation_participation_qualified(
                    &inner.federation,
                    &inner.preferences.federation,
                    current,
                    &lease.incarnation,
                )?;
                serde_json::to_value(step)
                    .map(Json)
                    .map_err(|_| ApiError::internal("discovery step encoding failed"))
            })
        }
        FederationParticipationCommand::Ensure {
            native_session_id,
            native_creation_id,
            directory: _,
        } => {
            let host = lease.with_current(&app, |inner, current| {
                federation_participation_qualified(
                    &inner.federation,
                    &inner.preferences.federation,
                    current,
                    &lease.incarnation,
                )?;
                Ok(current.peer.host_id.clone())
            })?;
            let handle = federation_entrypoint_peer(&app, &host)?;
            let described: FederationParticipationCatalog = handle
                .rpc
                .request(FederationRpcRoute::Participation(
                    lease.clone(),
                    FederationParticipationCommand::Describe {
                        native_session_id: native_session_id.clone(),
                    },
                ))
                .await?;
            if described.host != lease.channel.snapshot.peer
                || described.central != lease.channel.snapshot.central
                || described.link_incarnation != lease.incarnation
                || described.roots.len() != 1
                || described.next.is_some()
            {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            let described_roles_included = described.roles_included == Some(true);
            let root = described
                .roots
                .into_iter()
                .next()
                .filter(|root| {
                    root.session_id == native_session_id
                        && root.native_creation_id == native_creation_id
                })
                .ok_or_else(|| ApiError::conflict(FEDERATION_STALE_AUTHORITY))?;
            let mut participant = app
                .admit_automatic_mailbox_root(&handle, &lease, root, described_roles_included)
                .await?;
            if !include_role {
                participant.strip_role_metadata();
            }
            serde_json::to_value(participant)
                .map(Json)
                .map_err(|_| ApiError::internal("mailbox participant encoding failed"))
        }
        FederationParticipationCommand::Install {
            binding,
            native_creation_id,
        } => {
            if lease.channel.snapshot.local_role != FederationRole::Satellite {
                return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
            }
            federation_validate_binding_install(
                &binding,
                &native_creation_id,
                "automatic-mailbox-install",
            )?;
            run_blocking_api(move || {
                let _permit = permit;
                let current = lease.with_current(&app, |_, current| Ok(current.clone()))?;
                app.install_federation_mailbox_binding_preserving_history(
                    &current,
                    binding.clone(),
                    &native_creation_id,
                    Some(&lease),
                    true,
                )?;
                lease.with_current(&app, |inner, _| {
                    let root = federation_mailbox_root_locked(inner, &binding.identity.session_id)?;
                    if root.federation_native_creation_id != native_creation_id
                        || root.mailbox_binding() != Some(&binding)
                    {
                        return Err(federation_binding_unknown_outcome());
                    }
                    serde_json::to_value(FederationMailboxActor {
                        binding,
                        name: federation_mailbox_display_name(&root.session.name),
                    })
                    .map(Json)
                    .map_err(|_| ApiError::internal("mailbox actor encoding failed"))
                })
            })
            .await
        }
    }
}
