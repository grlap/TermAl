// Owns the local agent/API facade and authenticated domain-only mailbox route.
// Does not persist mailbox data on a satellite or automatically retry mutations.
// New routing beside mailboxes.rs; the bridge/CLI still use their own host.

use crate::api::run_blocking_api;
use crate::engram_host_adapter::sha256_hex;
use crate::federation_delivery_routes::FederationDeliveryCapability;
use crate::federation_identity::{FEDERATION_STALE_AUTHORITY, FederationRole};
use crate::federation_link::{FederationLinkLease, federation_stale_link};
use crate::federation_listener::{FederationAuthenticatedPeer, FederationListenerState};
use crate::federation_mailbox::alias::FederationMailboxAliasBasis;
use crate::federation_mailbox::bridge::mailbox_reference_handle;
use crate::federation_mailbox::errors::{
    federation_mailbox_error_response, federation_mailbox_upgrade_required,
};
use crate::federation_mailbox::identity::federation_mailbox_central_locked;
use crate::federation_mailbox::namespace::require_domain_mailbox_target;
use crate::federation_mailbox::participation::FederationMailboxDirectorySnapshot;
use crate::federation_mailbox::protocol::{
    FEDERATION_MAILBOX_REQUEST_BYTES, FEDERATION_MAILBOX_SCHEMA_VERSION,
    FEDERATION_MAILBOX_WIRE_VERSION, FederationMailboxOperation, FederationMailboxParticipant,
    FederationMailboxProtocol, FederationMailboxRequest, FederationMailboxResponse,
    federation_mailbox_unavailable,
};
use crate::federation_mailbox::reads::{
    FEDERATION_MAILBOX_FROZEN_KEYS, FEDERATION_MAILBOX_READ_TTL_MS, FederationMailboxClientRead,
    FederationMailboxReadFlight, federation_mailbox_read_expired,
};
use crate::federation_mailbox::rpc::{
    FEDERATION_MAILBOX_UNKNOWN_OUTCOME, federation_mailbox_unknown_outcome,
};
use crate::federation_rpc::FederationRpcRoute;
use crate::mailboxes::{MailboxReadResponse, MailboxSummary};
use crate::output_encoding::Json;
use crate::state::AppState;
use crate::wire::{ApiError, ApiErrorKind};
use anyhow::Result;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub(crate) async fn negotiate_federation_mailboxes(
    AxumPath(session): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<FederationMailboxProtocol>, ApiError> {
    state
        .federation_mailbox_operation(&session, FederationMailboxOperation::Protocol)
        .await
        .map(Json)
}

pub(crate) async fn join_federation_mailboxes(
    AxumPath(session): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<FederationMailboxParticipant>, ApiError> {
    run_blocking_api(move || state.join_federation_mailbox_session(&session))
        .await
        .map(Json)
}

#[cfg(test)]
pub(crate) async fn list_federation_mailbox_participants(
    AxumPath(session): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<Vec<FederationMailboxParticipant>>, ApiError> {
    list_federation_mailbox_participants_with_role(session, state, false).await
}

async fn list_federation_mailbox_participants_with_role(
    session: String,
    state: AppState,
    include_role: bool,
) -> Result<Json<Vec<FederationMailboxParticipant>>, ApiError> {
    state
        .mailbox_directory_snapshot_with_role(&session, include_role)
        .await
        .map(|snapshot| Json(snapshot.participants))
}

#[cfg(test)]
pub(crate) async fn list_federation_mailbox_directory(
    AxumPath(session): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<FederationMailboxDirectorySnapshot>, ApiError> {
    let mut snapshot =
        Box::pin(state.mailbox_directory_snapshot_with_role(&session, false)).await?;
    snapshot.alias_basis = None;
    Ok(Json(snapshot))
}

pub(crate) async fn list_federation_mailbox_directory_with_query(
    AxumPath(session): AxumPath<String>,
    State(state): State<AppState>,
    Query(query): Query<FederationMailboxDirectoryQuery>,
) -> Result<Json<FederationMailboxDirectorySnapshot>, ApiError> {
    let mut snapshot =
        Box::pin(state.mailbox_directory_snapshot_with_role(&session, query.include_role)).await?;
    snapshot.alias_basis = None;
    Ok(Json(snapshot))
}

pub(crate) async fn list_federation_mailbox_participants_with_basis(
    AxumPath(session): AxumPath<String>,
    State(state): State<AppState>,
    Query(query): Query<FederationMailboxDirectoryQuery>,
) -> Result<Response, ApiError> {
    if query.alias_basis {
        let directory = state
            .federation_mailbox_alias_directory_with_role(&session, query.include_role)
            .await?;
        Ok(Json(directory).into_response())
    } else {
        list_federation_mailbox_participants_with_role(session, state, query.include_role)
            .await
            .map(IntoResponse::into_response)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationMailboxDirectoryQuery {
    #[serde(default)]
    pub(crate) alias_basis: bool,
    #[serde(default)]
    pub(crate) include_role: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CreateFederationMailboxRequest {
    pub(crate) target_session_id: String,
}

pub(crate) async fn get_or_create_federation_mailbox(
    AxumPath(session): AxumPath<String>,
    State(state): State<AppState>,
    Json(request): Json<CreateFederationMailboxRequest>,
) -> Result<Json<MailboxSummary>, ApiError> {
    if !matches!(
        mailbox_reference_handle(&request.target_session_id),
        Ok(None)
    ) {
        return Err(ApiError::not_found(
            "mailbox reference requires explicit resolution",
        ));
    }
    state
        .federation_mailbox_operation(
            &session,
            FederationMailboxOperation::GetOrCreate {
                target: request.target_session_id,
            },
        )
        .await
        .map(Json)
}

impl AppState {
    pub(crate) async fn read_federation_mailbox(
        &self,
        session: &str,
        mailbox_id: String,
        after_sequence: Option<u64>,
        limit: u64,
        issue_receipt: bool,
        read_key: Option<String>,
    ) -> Result<MailboxReadResponse, ApiError> {
        if read_key
            .as_ref()
            .is_some_and(|key| key.len() > 160 || !issue_receipt)
        {
            return Err(ApiError::bad_request("invalid keyed receipt read"));
        }
        if !issue_receipt {
            return self
                .dispatch_federation_mailbox_operation(
                    session,
                    FederationMailboxOperation::Read {
                        mailbox_id,
                        after_sequence,
                        limit,
                        issue_receipt: false,
                    },
                )
                .await;
        }
        let binding = self
            .federation_mailbox_actor(session)?
            .ok_or_else(|| ApiError::conflict("session has no explicit central mailbox binding"))?
            .binding;
        let slot =
            sha256_hex(&serde_json::to_vec(&(session, &mailbox_id)).expect("read slot serializes"));
        let input = sha256_hex(
            &serde_json::to_vec(&(after_sequence, limit.clamp(1, 200), issue_receipt))
                .expect("read input serializes"),
        );
        let owner = Uuid::new_v4();
        let retained_key = {
            let mut intents = self
                .mailbox_store
                .federation_read_intents
                .lock()
                .expect("mailbox read intents poisoned");
            if intents.get(&slot).is_some_and(|intent| {
                !intent.in_flight
                    && intent.accepted.elapsed()
                        >= Duration::from_millis(FEDERATION_MAILBOX_READ_TTL_MS)
            }) {
                intents.remove(&slot);
                return Err(federation_mailbox_read_expired());
            }
            intents.retain(|_, intent| {
                intent.in_flight
                    || intent.accepted.elapsed()
                        < Duration::from_millis(FEDERATION_MAILBOX_READ_TTL_MS)
            });
            if let Some(intent) = intents.get_mut(&slot) {
                if intent.binding != binding {
                    intents.remove(&slot);
                    return Err(ApiError::conflict(format!(
                        "authority_changed; {FEDERATION_MAILBOX_UNKNOWN_OUTCOME}; reconcile the original read"
                    )));
                }
                if intent.input != input
                    || read_key
                        .as_ref()
                        .is_some_and(|key| intent.key.as_ref() != Some(key))
                {
                    return Err(ApiError::conflict(
                        "readKey input conflict; finish the identical retained read",
                    ));
                }
                if intent.in_flight {
                    return Err(ApiError::from_status(
                        StatusCode::TOO_MANY_REQUESTS,
                        "mailbox read resolution is in flight; repeat the identical read",
                    ));
                }
                intent.in_flight = true;
                intent.owner = owner;
                intent.key.clone()
            } else {
                if intents.len() >= FEDERATION_MAILBOX_FROZEN_KEYS {
                    return Err(ApiError::from_status(
                        StatusCode::TOO_MANY_REQUESTS,
                        "mailbox read intent capacity reached",
                    ));
                }
                intents.insert(
                    slot.clone(),
                    FederationMailboxClientRead {
                        binding,
                        input,
                        key: read_key.clone(),
                        accepted: std::time::Instant::now(),
                        in_flight: true,
                        owner,
                    },
                );
                read_key
            }
        };
        let _flight = FederationMailboxReadFlight {
            intents: &self.mailbox_store.federation_read_intents,
            slot: slot.clone(),
            owner,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let read = async {
            let resolve = retained_key.is_some();
            let key = if let Some(key) = retained_key {
                key
            } else {
                let protocol: FederationMailboxProtocol = self
                    .dispatch_federation_mailbox_operation(
                        session,
                        FederationMailboxOperation::Protocol,
                    )
                    .await?;
                if protocol.protocol_version != FEDERATION_MAILBOX_WIRE_VERSION
                    || protocol.schema_version != FEDERATION_MAILBOX_SCHEMA_VERSION
                {
                    return Err(federation_mailbox_upgrade_required());
                }
                protocol.read_key.ok_or_else(|| ApiError::from_status(StatusCode::TOO_MANY_REQUESTS,
                    "mailbox frozen-page capacity reached; resolve a retained pending page first"))?
            };
            if let Some(intent) = self
                .mailbox_store
                .federation_read_intents
                .lock()
                .expect("mailbox read intents poisoned")
                .get_mut(&slot)
                .filter(|intent| intent.owner == owner)
            {
                intent.key = Some(key.clone());
            }
            let operation = |resolve| FederationMailboxOperation::ReadKeyed {
                mailbox_id: mailbox_id.clone(),
                after_sequence,
                limit,
                issue_receipt,
                read_key: key.clone(),
                resolve,
            };
            let first: MailboxReadResponse = self
                .dispatch_federation_mailbox_operation(session, operation(resolve))
                .await?;
            if first.receipt_state.as_deref() == Some("receiptPending") {
                // Only a returned pending page licenses automatic resolution.
                // Transport/authority errors remain explicit UNKNOWN outcomes.
                let exact_key = first
                    .read_key
                    .clone()
                    .ok_or_else(|| ApiError::bad_gateway("pending page omitted readKey"))?;
                if let Some(intent) = self
                    .mailbox_store
                    .federation_read_intents
                    .lock()
                    .expect("mailbox read intents poisoned")
                    .get_mut(&slot)
                    .filter(|intent| intent.owner == owner)
                {
                    intent.key = Some(exact_key.clone());
                }
                let second = self
                    .dispatch_federation_mailbox_operation(
                        session,
                        FederationMailboxOperation::ReadKeyed {
                            mailbox_id,
                            after_sequence,
                            limit,
                            issue_receipt,
                            read_key: exact_key,
                            resolve: true,
                        },
                    )
                    .await;
                match second {
                    Ok(page) => return Ok(page),
                    Err(error) => return Err(error),
                }
            }
            Ok(first)
        };
        let result = tokio::time::timeout_at(deadline, read).await
            .map_err(|_| federation_mailbox_unknown_outcome(StatusCode::SERVICE_UNAVAILABLE,
                "central mailbox read handler_deadline; repeat the identical read to resolve its retained key"))?;
        let mut intents = self
            .mailbox_store
            .federation_read_intents
            .lock()
            .expect("mailbox read intents poisoned");
        if intents
            .get(&slot)
            .is_some_and(|intent| intent.owner == owner)
        {
            match &result {
                Ok(page) if page.receipt_state.as_deref() != Some("receiptPending") => {
                    intents.remove(&slot);
                }
                Ok(page) => {
                    intents.get_mut(&slot).expect("intent checked").key = page.read_key.clone();
                }
                Err(error) if error.kind == Some(ApiErrorKind::FederationMailboxReadExpired) => {
                    intents.remove(&slot);
                }
                Err(error) if error.kind == Some(ApiErrorKind::FederationMailboxReadNotFound) => {
                    intents.remove(&slot);
                }
                Err(error)
                    if error.kind
                        == Some(ApiErrorKind::MailboxParticipantRetiredDuringRead {
                            before_page: true,
                        }) =>
                {
                    intents.remove(&slot);
                }
                Err(_) => {}
            }
        }
        drop(intents);
        result
    }

    pub(crate) async fn federation_mailbox_operation<T: DeserializeOwned>(
        &self,
        session: &str,
        mut operation: FederationMailboxOperation,
    ) -> Result<T, ApiError> {
        if let FederationMailboxOperation::GetOrCreate { target } = &operation {
            require_domain_mailbox_target(target)?;
        }
        if !matches!(
            &operation,
            FederationMailboxOperation::Protocol | FederationMailboxOperation::Register
        ) {
            self.ensure_automatic_mailbox_participation(
                session,
                matches!(&operation, FederationMailboxOperation::Directory { .. }),
            )
            .await?;
        }
        if let FederationMailboxOperation::GetOrCreate { target } = &mut operation {
            let role = self
                .inner
                .lock()
                .expect("state mutex poisoned")
                .preferences
                .federation
                .role;
            *target = self
                .resolve_delivery_recipient(session, role, target)
                .await?
                .session_id;
        }
        if let FederationMailboxOperation::Read {
            mailbox_id,
            after_sequence,
            limit,
            issue_receipt,
        } = operation
        {
            let page = self
                .read_federation_mailbox(
                    session,
                    mailbox_id,
                    after_sequence,
                    limit,
                    issue_receipt,
                    None,
                )
                .await?;
            return serde_json::from_value(
                serde_json::to_value(page)
                    .map_err(|_| ApiError::internal("mailbox page encoding failed"))?,
            )
            .map_err(|_| ApiError::bad_gateway("invalid mailbox page schema"));
        }
        if let FederationMailboxOperation::Send { target, .. }
        | FederationMailboxOperation::GetOrCreate { target } = &operation
        {
            if !matches!(mailbox_reference_handle(target), Ok(None)) {
                return Err(ApiError::not_found(
                    "mailbox reference requires explicit resolution",
                ));
            }
        }
        if let FederationMailboxOperation::Send { .. } = &operation {
            let delivery = self.prepare_federation_delivery(session, operation).await?;
            let value = self
                .send_prepared_federation_delivery(session, delivery)
                .await?;
            return serde_json::from_value(
                serde_json::to_value(value)
                    .map_err(|_| ApiError::internal("delivery response encoding failed"))?,
            )
            .map_err(|_| ApiError::bad_gateway("invalid delivery response schema"));
        }
        self.dispatch_federation_mailbox_operation(session, operation)
            .await
    }

    pub(crate) async fn dispatch_federation_mailbox_operation<T: DeserializeOwned>(
        &self,
        session: &str,
        operation: FederationMailboxOperation,
    ) -> Result<T, ApiError> {
        if matches!(
            &operation,
            FederationMailboxOperation::SendExact { .. }
                | FederationMailboxOperation::CancelExact { .. }
        ) {
            let capability = self
                .negotiate_federation_delivery_capability(session)
                .await?;
            if !capability.supported {
                let delivery = match &operation {
                    FederationMailboxOperation::SendExact { delivery }
                    | FederationMailboxOperation::CancelExact { delivery } => delivery,
                    _ => unreachable!("exact operation checked above"),
                };
                return Err(self
                    .refuse_unsupported_federation_delivery(session, delivery, capability)
                    .await?);
            }
            return self
                .dispatch_federation_delivery_operation(session, operation, &capability)
                .await;
        }
        self.dispatch_federation_mailbox_operation_with_capability(session, operation, None)
            .await
            .map(|(value, _)| value)
    }

    // Return the lease that authenticated this response, rather than selecting
    // a second link when a caller later uses negotiated capability evidence.
    pub(crate) async fn dispatch_federation_mailbox_operation_with_capability<
        T: DeserializeOwned,
    >(
        &self,
        session: &str,
        operation: FederationMailboxOperation,
        capability: Option<&FederationDeliveryCapability>,
    ) -> Result<(T, Option<FederationLinkLease>), ApiError> {
        self.dispatch_federation_mailbox_operation_with_alias_basis(session, operation, capability)
            .await
            .map(|(value, lease, _)| (value, lease))
    }

    pub(crate) async fn dispatch_federation_mailbox_operation_with_alias_basis<
        T: DeserializeOwned,
    >(
        &self,
        session: &str,
        operation: FederationMailboxOperation,
        capability: Option<&FederationDeliveryCapability>,
    ) -> Result<
        (
            T,
            Option<FederationLinkLease>,
            Option<FederationMailboxAliasBasis>,
        ),
        ApiError,
    > {
        let (settings, actor) = {
            let actor = self.federation_mailbox_actor(session)?;
            let inner = self.inner.lock().expect("state mutex poisoned");
            (inner.preferences.federation.clone(), actor)
        };
        if !settings.enabled || settings.role == FederationRole::Standalone {
            return Err(ApiError::not_found(
                "domain mailbox participation is disabled",
            ));
        }
        if actor.is_none() && !matches!(operation, FederationMailboxOperation::Protocol) {
            return Err(ApiError::conflict(
                "session has no explicit central mailbox binding",
            ));
        }
        let central = settings
            .central
            .ok_or_else(|| ApiError::conflict(FEDERATION_STALE_AUTHORITY))?;
        if capability.is_some_and(|proof| {
            proof.central != central
                || (proof.lease.is_some() != (settings.role == FederationRole::Satellite))
        }) {
            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
        }
        let expected = actor.as_ref().map(|actor| actor.binding.clone());
        let acknowledged_mailbox = match &operation {
            FederationMailboxOperation::Acknowledge { mailbox_id, .. } => Some(mailbox_id.clone()),
            _ => None,
        };
        let request = FederationMailboxRequest {
            protocol_version: FEDERATION_MAILBOX_WIRE_VERSION,
            schema_version: FEDERATION_MAILBOX_SCHEMA_VERSION.to_owned(),
            central: central.clone(),
            actor,
            operation,
        };
        let (response, lease): (FederationMailboxResponse, _) =
            if settings.role == FederationRole::Central {
                let app = self.clone();
                (
                    run_blocking_api(move || app.execute_federation_mailbox(request, None)).await?,
                    None,
                )
            } else {
                let peer = self
                    .federation_peer_handle(&central.host_id)
                    .ok_or_else(federation_mailbox_unavailable)?;
                let lease = if let Some(proof) = capability {
                    let lease = proof
                        .lease
                        .as_ref()
                        .ok_or_else(|| ApiError::conflict(FEDERATION_STALE_AUTHORITY))?;
                    if !Arc::ptr_eq(&lease.channel.state, &peer.channel.state) {
                        return Err(federation_stale_link());
                    }
                    lease.with_current(self, |_, _| Ok(()))?;
                    lease.clone()
                } else {
                    peer.channel
                        .current_lease()
                        .map_err(|_| federation_mailbox_unavailable())?
                };
                let response = peer
                    .rpc
                    .request(FederationRpcRoute::Mailbox(lease.clone(), request))
                    .await?;
                (response, Some(lease))
            };
        if response.protocol_version != FEDERATION_MAILBOX_WIRE_VERSION
            || response.schema_version != FEDERATION_MAILBOX_SCHEMA_VERSION
        {
            return Err(federation_mailbox_upgrade_required());
        }
        if response.central != central {
            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
        }
        // A delayed reply cannot be attached to a recreated local session or
        // to a binding replaced while the off-lock transport was in flight.
        if self
            .federation_mailbox_actor(session)?
            .map(|actor| actor.binding)
            != expected
        {
            return Err(ApiError::conflict(FEDERATION_STALE_AUTHORITY));
        }
        if let (Some(mailbox), Some(binding), Some(lease)) =
            (acknowledged_mailbox, expected, lease.as_ref())
        {
            let summary: MailboxSummary = serde_json::from_value(response.value.clone())
                .map_err(|_| ApiError::bad_gateway("invalid central ACK response"))?;
            if summary.id != mailbox {
                return Err(ApiError::conflict("central ACK mailbox mismatch"));
            }
            let app = self.clone();
            let lease = lease.clone();
            run_blocking_api(move || {
                app.retain_federation_executor_mailbox_ack(&binding, &summary, &lease)
            })
            .await?;
        }
        serde_json::from_value(response.value)
            .map(|value| (value, lease, response.alias_basis))
            .map_err(|_| ApiError::bad_gateway("invalid central mailbox response schema"))
    }
}

pub(crate) fn federation_mailbox_routes() -> Router<FederationListenerState> {
    Router::new().route(
        "/federation/v1/mailbox",
        post(serve_federation_mailbox)
            .layer(DefaultBodyLimit::max(FEDERATION_MAILBOX_REQUEST_BYTES)),
    )
}

async fn serve_federation_mailbox(
    axum::Extension(peer): axum::Extension<FederationAuthenticatedPeer>,
    Query(query): Query<FederationMailboxDirectoryQuery>,
    Json(mut request): Json<FederationMailboxRequest>,
) -> Result<Response, ApiError> {
    if let FederationMailboxOperation::Directory {
        alias_basis,
        include_role,
    } = &mut request.operation
    {
        // The existing MAC binds the full URI including this query. Old
        // centrals ignore it and return the legacy response with no basis.
        *alias_basis = query.alias_basis;
        *include_role = query.include_role;
    }
    let lease = peer.lease.ok_or_else(federation_stale_link)?;
    let permit = peer
        .mailbox_permit
        .ok_or_else(federation_mailbox_unavailable)?;
    let app = lease
        .channel
        .app
        .clone()
        .ok_or_else(federation_mailbox_unavailable)?;
    let original = request.clone();
    let result = run_blocking_api(move || {
        let _permit = permit;
        lease.with_current(&app, |inner, _| {
            federation_mailbox_central_locked(inner).map(|_| ())
        })?;
        let response = app.execute_federation_mailbox(request, Some(lease.clone()))?;
        lease.channel.control.observe("mailboxExecuted", 0);
        let current = lease.with_current(&app, |inner, _| {
            federation_mailbox_central_locked(inner).map(|_| ())
        });
        lease
            .channel
            .control
            .observe("mailboxPostcheck", u64::from(current.is_err()));
        // Execution has already returned a receipt. A failure observed here
        // cannot prove refusal, even if authority settles before middleware
        // revalidation. Preserve same-key recovery at this exact boundary.
        current.map_err(|_| {
            federation_mailbox_unknown_outcome(
                StatusCode::SERVICE_UNAVAILABLE,
                "mailbox authority changed after execution",
            )
        })?;
        Ok(response)
    })
    .await;
    Ok(match result {
        Ok(response) => Json(response).into_response(),
        Err(error) => federation_mailbox_error_response(&original, error),
    })
}
