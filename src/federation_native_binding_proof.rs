// Authenticated read-only proof of an already installed native binding.
// Never installs a binding, creates a runtime, or registers a participant.

use crate::federation_identity::{
    FEDERATION_STALE_AUTHORITY, FederationHostIdentity, FederationPeerSnapshot, FederationRole,
};
use crate::federation_link::{FEDERATION_PROTOCOL_VERSION, federation_stale_link};
use crate::federation_listener::FederationAuthenticatedPeer;
use crate::federation_mailbox_protocol::{
    FederationMailboxBinding, federation_mailbox_root_locked,
};
use crate::federation_rpc::federation_transport_unavailable;
use crate::output_encoding::Json;
use crate::wire::ApiError;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationNativeBindingRequest {
    pub(crate) protocol_version: u16,
    pub(crate) request_id: String,
    pub(crate) binding: FederationMailboxBinding,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationNativeBindingProof {
    pub(crate) protocol_version: u16,
    pub(crate) request_id: String,
    pub(crate) central: FederationHostIdentity,
    pub(crate) host: FederationHostIdentity,
    pub(crate) native_session_id: String,
    pub(crate) native_creation_id: String,
    pub(crate) binding: FederationMailboxBinding,
    pub(crate) link_incarnation: String,
    pub(crate) authority: FederationPeerSnapshot,
}

pub(crate) async fn serve_federation_native_binding(
    axum::Extension(peer): axum::Extension<FederationAuthenticatedPeer>,
    Json(request): Json<FederationNativeBindingRequest>,
) -> Result<Json<FederationNativeBindingProof>, ApiError> {
    request.binding.validate()?;
    if request.protocol_version != FEDERATION_PROTOCOL_VERSION
        || Uuid::parse_str(&request.request_id).is_err()
    {
        return Err(ApiError::bad_request(
            "invalid native binding proof request",
        ));
    }
    let lease = peer.lease.ok_or_else(federation_stale_link)?;
    let app = lease
        .channel
        .app
        .clone()
        .ok_or_else(federation_transport_unavailable)?;
    // One coherent current, durable state observation under link -> state.
    let proof = lease.with_current(&app, |inner, authority| {
        if authority.local_role != FederationRole::Satellite
            || inner.federation.admission_quarantine.is_some()
            || request.binding.central != authority.peer
            || request.binding.identity.host_id != authority.local.host_id
        {
            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
        }
        let record = federation_mailbox_root_locked(inner, &request.binding.identity.session_id)?;
        if record.mailbox_binding() != Some(&request.binding) {
            return Err(ApiError::conflict("native binding is missing or changed"));
        }
        Ok(FederationNativeBindingProof {
            protocol_version: FEDERATION_PROTOCOL_VERSION,
            request_id: request.request_id.clone(),
            central: authority.central.clone(),
            host: authority.local.clone(),
            native_session_id: record.session.id.clone(),
            native_creation_id: record.federation_native_creation_id.clone(),
            binding: request.binding.clone(),
            link_incarnation: lease.incarnation.clone(),
            authority: authority.clone(),
        })
    })?;
    Ok(Json(proof))
}
