// Public routine-mail routing into the authenticated, immutable native home.
// Explicit native locators reuse this facade; it never invokes a provider or joins a domain.

use crate::api::run_blocking_api;
use crate::federation::link::{FederationLinkLease, federation_stale_link};
use crate::federation::mailbox::{
    FederationMailboxAlias, federation_mailbox_root_locked, federation_mailbox_unknown_outcome,
    native_mailbox_local_target_error,
};
use crate::federation::registry::{FederationHostIdentity, FederationPeerSnapshot, FederationRole};
use crate::federation::runtime::FederationPeerHandle;
use crate::mailbox_relay::errors::native_mailbox_home_association_missing;
use crate::mailbox_relay::protocol::{
    MailboxRelayAppend, MailboxRelayConversation, MailboxRelayDescriptor, MailboxRelayHome,
    MailboxRelayLocator, MailboxRelayOperation, MailboxRelayPrincipal, MailboxRelaySummary,
    same_mailbox_relay_enrollment, valid_mailbox_relay_name,
};
use crate::mailbox_relay::rpc::{MailboxRelayAuthority, NATIVE_MAILBOX_RELAY_LINK_CHANGED};
use crate::mailbox_relay::store::relay_store_error;
use crate::mailbox_test_request::MailboxTestSendCustody;
use crate::mailboxes::{
    AcknowledgeMailboxRequest, MailboxAppendReceipt, MailboxMessage, MailboxReadResponse,
    MailboxSummary, ReadMailboxRequest, SendMailboxMessageRequest, mailbox_api_error,
    mailbox_current_status_unavailable,
};
use crate::state::AppState;
use crate::turns::RemoteTransport;
use crate::wire::{ApiError, ApiErrorKind};
use anyhow::Result;
use axum::http::StatusCode;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxRelayListing {
    pub(crate) mailboxes: Vec<MailboxSummary>,
    pub(crate) unavailable_relay_homes: Vec<MailboxRelayUnavailableHome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unavailable_central_domain: Option<MailboxRelayUnavailableDomain>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) unavailable_prior_domains: Vec<MailboxUnavailablePriorDomain>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxUnavailablePriorDomain {
    pub(crate) central: FederationHostIdentity,
    pub(crate) participant_id: String,
    pub(crate) reason: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxRelayUnavailableDomain {
    pub(crate) central: FederationHostIdentity,
    pub(crate) availability: &'static str,
    pub(crate) status: u16,
    pub(crate) error: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxRelayUnavailableHome {
    pub(crate) home: MailboxRelayHome,
    pub(crate) availability: &'static str,
    pub(crate) status: u16,
    pub(crate) error: String,
}

fn public_mailbox_relay_summary(
    home: &MailboxRelayHome,
    mut summary: MailboxSummary,
) -> Result<MailboxSummary, ApiError> {
    summary.id = MailboxRelayLocator::encode(home, &summary.id, false)?;
    Ok(summary)
}

fn public_mailbox_relay_message(
    home: &MailboxRelayHome,
    mut message: MailboxMessage,
) -> Result<MailboxMessage, ApiError> {
    message.id = MailboxRelayLocator::encode(home, &message.id, true)?;
    message.mailbox_id = MailboxRelayLocator::encode(home, &message.mailbox_id, false)?;
    Ok(message)
}

pub(crate) const NATIVE_MAILBOX_RELAY_PEER_UNAVAILABLE: &str =
    "native mailbox relay requires an enrolled authenticated peer with relay support";
const NATIVE_MAILBOX_RELAY_RECOVERY_PEER_UNAVAILABLE: &str = "native mailbox has no saved association for this caller and mailbox (home=remote, peer_handle=absent)";

fn mailbox_relay_home_unavailable(error: &ApiError) -> bool {
    let link_down = error.status == StatusCode::CONFLICT
        && (error.message == federation_stale_link().message
            || error.message == NATIVE_MAILBOX_RELAY_PEER_UNAVAILABLE
            || error.message == NATIVE_MAILBOX_RELAY_RECOVERY_PEER_UNAVAILABLE);
    link_down
        || matches!(
            error.status,
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
        )
}

/// An exact read whose remote home the relay cannot reach now: the link is
/// down or changed, no relay peer handle is held, or the transport gave no
/// usable answer. It reads as 503 current status unavailable; any other
/// error, such as a membership or enrollment change, is left as it was.
pub(crate) fn mailbox_relay_current_status_unavailable(error: ApiError) -> ApiError {
    if mailbox_relay_home_unavailable(&error) {
        return mailbox_current_status_unavailable(ApiError::from_status(
            StatusCode::SERVICE_UNAVAILABLE,
            error.message,
        ));
    }
    error
}

pub(crate) const UNKNOWN_NATIVE_MAILBOX_LOCATOR_CODE: &str = "unknown_native_mailbox_locator";

pub(crate) fn unknown_native_mailbox_locator() -> ApiError {
    ApiError::not_found(format!(
        "{UNKNOWN_NATIVE_MAILBOX_LOCATOR_CODE}: This relay locator matches no mailbox or message \
         visible to the caller. Copy it exactly from the TermAl tool output or original host wake."
    ))
    .with_kind(ApiErrorKind::UnknownNativeMailboxLocator)
}

pub(crate) fn mailbox_relay_locator_lookup_error(error: anyhow::Error) -> ApiError {
    let error = mailbox_api_error(error);
    if error.status == StatusCode::NOT_FOUND {
        unknown_native_mailbox_locator()
    } else {
        error
    }
}

fn mailbox_relay_page_unavailable(error: ApiError) -> ApiError {
    if mailbox_relay_home_unavailable(&error) || mailbox_relay_recovery_link_changed(&error) {
        let cause = error
            .message
            .split(';')
            .next()
            .unwrap_or(&error.message)
            .trim();
        return ApiError::from_status(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "mailbox page unavailable: the original home could not be reached or gave no usable answer ({cause}); \
             this read does not reconnect the peer; try the read again later after the configured connection recovers"
            ),
        );
    }
    error
}

// This is the local association commit's lease fence, not a storage failure.
// Keep writer-busy and immutable-identity refusals out of the home mapper.
fn mailbox_relay_recovery_link_changed(error: &ApiError) -> bool {
    error.status == StatusCode::CONFLICT && error.message == NATIVE_MAILBOX_RELAY_LINK_CHANGED
}

fn public_mailbox_relay_receipt(
    home: &MailboxRelayHome,
    mut receipt: MailboxAppendReceipt,
) -> Result<MailboxAppendReceipt, ApiError> {
    receipt.mailbox_id = MailboxRelayLocator::encode(home, &receipt.mailbox_id, false)?;
    receipt.message_id = MailboxRelayLocator::encode(home, &receipt.message_id, true)?;
    // The home's own line names its local id; the send route writes the line
    // again for the locator the caller holds.
    receipt.receipt_note = None;
    Ok(receipt)
}

impl AppState {
    fn mailbox_relay_current_native(&self, actor: &MailboxRelayPrincipal) -> Result<(), ApiError> {
        if self
            .native_mailbox_relay_descriptor(&actor.native_session_id)?
            .principal
            != *actor
        {
            return Err(ApiError::conflict(
                "native mailbox caller was replaced; no fallback",
            ));
        }
        Ok(())
    }

    pub(crate) fn mailbox_relay_peer(
        &self,
        actor: &MailboxRelayPrincipal,
        conversation: &MailboxRelayConversation,
    ) -> Result<
        (
            Arc<FederationPeerHandle>,
            FederationLinkLease,
            FederationPeerSnapshot,
        ),
        ApiError,
    > {
        conversation.require_member(actor)?;
        self.mailbox_relay_current_native(actor)?;
        let other = conversation
            .participants
            .iter()
            .find(|participant| *participant != actor)
            .ok_or_else(|| ApiError::conflict("native mailbox peer missing"))?;
        let peer = self.federation_peer_snapshot(&other.host.host_id)?;
        if peer.local != actor.host
            || peer.peer != other.host
            || peer.central != conversation.home.host
        {
            return Err(ApiError::conflict(
                "native mailbox enrollment/home changed; no fallback",
            ));
        }
        let handle = self
            .federation_peer_handle(&peer.peer.host_id)
            .ok_or_else(|| ApiError::conflict(NATIVE_MAILBOX_RELAY_PEER_UNAVAILABLE))?;
        let lease = handle.channel.current_lease()?;
        lease.with_current(self, |_, current| {
            if !current.same_transport_as(&peer) {
                return Err(federation_stale_link());
            }
            Ok(())
        })?;
        Ok((handle, lease, peer))
    }

    pub(crate) async fn call_native_mailbox_home<T: DeserializeOwned>(
        &self,
        actor: &MailboxRelayPrincipal,
        conversation: &MailboxRelayConversation,
        operation: MailboxRelayOperation,
    ) -> Result<T, ApiError> {
        if conversation.home.host == actor.host
            && matches!(
                &operation,
                MailboxRelayOperation::List { .. }
                    | MailboxRelayOperation::Read { .. }
                    | MailboxRelayOperation::ReadMessage { .. }
                    | MailboxRelayOperation::Acknowledge { .. }
            )
        {
            conversation.require_member(actor)?;
            let app = self.clone();
            let actor = actor.clone();
            let home = conversation.home.clone();
            let value = run_blocking_api(move || {
                app.execute_local_mailbox_relay_history(&actor, &home, operation)
            })
            .await?;
            return serde_json::from_value(value)
                .map_err(|_| ApiError::internal("invalid local native mailbox history reply"));
        }
        let app = self.clone();
        let owner = actor.clone();
        let mailbox = conversation.clone();
        let (handle, lease, _) =
            run_blocking_api(move || app.mailbox_relay_peer(&owner, &mailbox)).await?;
        let value = if conversation.home.host == actor.host {
            let app = self.clone();
            let origin = actor.host.clone();
            let lease = lease.clone();
            let value =
                run_blocking_api(move || app.execute_mailbox_relay(operation, &lease, &origin))
                    .await?;
            serde_json::from_value(value)
                .map_err(|_| ApiError::internal("invalid local native mailbox reply"))?
        } else {
            self.request_mailbox_relay(&handle, &lease, operation)
                .await?
        };
        let app = self.clone();
        let owner = actor.clone();
        run_blocking_api(move || app.mailbox_relay_current_native(&owner)).await?;
        Ok(value)
    }

    fn mailbox_relay_locator(
        &self,
        target: &str,
    ) -> Result<Option<(String, FederationPeerSnapshot)>, ApiError> {
        if target.starts_with("host:") {
            let alias = FederationMailboxAlias::parse(target, None)
                .map_err(|error| ApiError::bad_request(error.to_string()))?;
            if let FederationMailboxAlias::HostNative { host, session_id } = alias {
                let host = host.to_string();
                {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    if inner
                        .federation
                        .local
                        .as_ref()
                        .is_some_and(|local| local.host_id == host)
                    {
                        return Ok(None);
                    }
                    let settings = &inner.preferences.federation;
                    if settings.enabled
                        && settings.role == FederationRole::Satellite
                        && settings
                            .central
                            .as_ref()
                            .is_some_and(|central| central.host_id != host)
                    {
                        return Err(ApiError::bad_request(
                            "native satellite-to-sibling mailbox delivery is unsupported; a satellite's native remote target must be its configured Central. \
                             For a new domain message, use the canonical domain-session- id returned by this host's termal_list_sessions; \
                             delivery saves mail but does not wake the recipient without an executor grant",
                        ));
                    }
                }
                return self
                    .federation_peer_snapshot(&host)
                    .map(|peer| Some((session_id.to_owned(), peer)));
            }
            return Ok(None);
        }
        if !target.starts_with("session-") {
            return Ok(None);
        }
        let Some(proxy) = self
            .remote_session_target(target)
            .map_err(native_mailbox_local_target_error)?
        else {
            return Ok(None);
        };
        if !proxy.remote.enabled || proxy.remote.transport != RemoteTransport::Ssh {
            return Err(ApiError::conflict(
                "remote mailbox locator is disabled or unsupported",
            ));
        }
        let peers = self.federation_peer_snapshots()?;
        let mut matches = peers.into_iter().filter(|peer| {
            proxy.remote.host.as_deref() == Some(peer.endpoint.ssh_host.as_str())
                && proxy.remote.port.unwrap_or(22) == peer.endpoint.ssh_port
                && proxy
                    .remote
                    .user
                    .as_deref()
                    .is_none_or(|user| user == peer.endpoint.ssh_user)
        });
        let peer=matches.next().ok_or_else(||ApiError::conflict(
            "remote root has no matching enrolled authenticated host pair for routine mailbox relay"))?;
        if matches.next().is_some() {
            return Err(ApiError::conflict(
                "remote mailbox host locator is ambiguous",
            ));
        }
        Err(ApiError::not_found(format!(
            "a bare session id selects a local root, not a remote projection; use host:{}::{} for the remote native session",
            peer.peer.host_id, proxy.remote_session_id,
        )))
    }

    pub(crate) async fn send_native_mailbox_relay(
        &self,
        session: &str,
        request: &SendMailboxMessageRequest,
    ) -> Result<Option<MailboxAppendReceipt>, ApiError> {
        self.send_native_mailbox_relay_with_test_custody(session, request, None)
            .await
    }

    pub(crate) async fn send_native_mailbox_relay_with_test_custody(
        &self,
        session: &str,
        request: &SendMailboxMessageRequest,
        custody: Option<&MailboxTestSendCustody>,
    ) -> Result<Option<MailboxAppendReceipt>, ApiError> {
        let app = self.clone();
        let session_owned = session.to_owned();
        let key = request.idempotency_key.clone();
        let (pin, retained_domain) = run_blocking_api(move || {
            let pin = app
                .mailbox_store
                .mailbox_relay_intent(&session_owned, &key)
                .map_err(mailbox_api_error)?;
            let retained_domain = if pin.is_none() {
                let creation = {
                    let inner = app.inner.lock().expect("state mutex poisoned");
                    federation_mailbox_root_locked(&inner, &session_owned)?
                        .federation_native_creation_id
                        .clone()
                };
                app.mailbox_store
                    .native_sender_has_domain_intent(&session_owned, &creation, &key)
                    .map_err(mailbox_api_error)?
            } else {
                false
            };
            Ok((pin, retained_domain))
        })
        .await?;
        if retained_domain {
            return Ok(None);
        }
        let relay_reference = request.target_session_id.starts_with("relay-principal-");
        // Existing pins are resolved before looking at a mutable proxy or taking
        // any legacy route. An unchanged retry always reaches the original home.
        let locator = if pin.is_none() && !relay_reference {
            self.mailbox_relay_locator(&request.target_session_id)?
        } else {
            None
        };
        if pin.is_none() && !relay_reference && locator.is_none() {
            return Ok(None);
        }
        if request
            .class
            .as_deref()
            .is_some_and(|class| class != "routine")
        {
            return Err(ApiError::bad_request(
                "native mailboxes support only class `routine`",
            ));
        }
        let sender = self.native_mailbox_relay_descriptor(session)?;
        let (conversation, target, pinned_peer) = if let Some((
            conversation,
            peer,
            requested_target,
        )) = pin
        {
            if requested_target != request.target_session_id {
                return Err(ApiError::conflict(
                    "native mailbox idempotency key is pinned to another requested target",
                ));
            }
            conversation.require_member(&sender.principal)?;
            let target = conversation
                .participants
                .iter()
                .find(|actor| **actor != sender.principal)
                .cloned()
                .ok_or_else(|| ApiError::conflict("native mailbox pinned target missing"))?;
            let target = MailboxRelayDescriptor {
                name: target.native_session_id.clone(),
                principal: target,
            };
            (conversation, target, Some(peer))
        } else if relay_reference {
            let app = self.clone();
            let actor = sender.principal.clone();
            let conversations = run_blocking_api(move || {
                app.mailbox_store
                    .mailbox_relay_conversations(&actor)
                    .map_err(mailbox_api_error)
            })
            .await?;
            let conversation = conversations
                .into_iter()
                .find(|conversation| {
                    conversation
                        .participants
                        .iter()
                        .any(|actor| actor.participant_key() == request.target_session_id)
                })
                .ok_or_else(|| {
                    ApiError::not_found("native mailbox reply principal not found for this caller")
                })?;
            let target = conversation
                .participants
                .iter()
                .find(|actor| actor.participant_key() == request.target_session_id)
                .cloned()
                .ok_or_else(|| ApiError::not_found("native mailbox reply principal missing"))?;
            if target == sender.principal {
                return Err(ApiError::bad_request(
                    "native mailbox cannot send to itself",
                ));
            }
            let target = MailboxRelayDescriptor {
                name: target.native_session_id.clone(),
                principal: target,
            };
            (conversation, target, None)
        } else {
            let (native, peer) =
                locator.ok_or_else(|| ApiError::conflict("native mailbox locator missing"))?;
            let handle=self.federation_peer_handle(&peer.peer.host_id).ok_or_else(||ApiError::conflict(
                "native mailbox relay requires the enrolled authenticated peer to be connected"))?;
            let lease = handle.channel.current_lease()?;
            let target: MailboxRelayDescriptor = self
                .request_mailbox_relay(
                    &handle,
                    &lease,
                    MailboxRelayOperation::Describe {
                        native_session_id: native.clone(),
                    },
                )
                .await?;
            target.principal.validate()?;
            if target.principal.host != peer.peer
                || target.principal.native_session_id != native
                || !valid_mailbox_relay_name(&target.name)
            {
                return Err(ApiError::conflict(
                    "authenticated remote mailbox descriptor mismatch",
                ));
            }
            // Re-resolve the exact locator after the proof; no changed peer may
            // publish a send admitted under an older endpoint snapshot.
            let current = self
                .mailbox_relay_locator(&request.target_session_id)?
                .ok_or_else(|| ApiError::conflict("remote mailbox locator changed"))?;
            if current.0 != native || !current.1.same_transport_as(&peer) {
                return Err(ApiError::conflict(
                    "remote mailbox locator changed during proof",
                ));
            }
            let home_principal = if peer.central == sender.principal.host {
                &sender.principal
            } else {
                &target.principal
            };
            let home = MailboxRelayHome {
                host: peer.central.clone(),
                store_id: home_principal.store_id.clone(),
            };
            (
                MailboxRelayConversation::new(
                    home,
                    sender.principal.clone(),
                    target.principal.clone(),
                )?,
                target,
                None,
            )
        };
        let (handle, lease, peer) = self.mailbox_relay_peer(&sender.principal, &conversation)?;
        if pinned_peer
            .as_ref()
            .is_some_and(|pinned| !same_mailbox_relay_enrollment(pinned, &peer))
        {
            return Err(ApiError::conflict(
                "native mailbox pinned enrollment changed; reconcile, do not retarget",
            ));
        }
        let fresh: MailboxRelayDescriptor = self
            .request_mailbox_relay(
                &handle,
                &lease,
                MailboxRelayOperation::Describe {
                    native_session_id: target.principal.native_session_id.clone(),
                },
            )
            .await?;
        if fresh.principal != target.principal {
            return Err(ApiError::conflict(
                "native mailbox target was replaced; original request remains pinned",
            ));
        }
        let bound_custody = custody
            .map(|captured| captured.for_recipient(&target.principal))
            .transpose()?;
        let append = MailboxRelayAppend {
            test_request: bound_custody
                .as_ref()
                .map(|captured| captured.payload.clone()),
            requested_target: request.target_session_id.clone(),
            conversation: conversation.clone(),
            sender: sender.principal.clone(),
            target: target.principal,
            sender_name: sender.name,
            target_name: fresh.name,
            message: request.message.clone(),
            idempotency_key: request.idempotency_key.clone(),
            topic: request.topic.clone(),
            state_stamp: request.state_stamp.clone(),
        };
        append.input()?;
        let authority = MailboxRelayAuthority {
            app: self.clone(),
            lease: lease.clone(),
            native: vec![sender.principal.clone()],
            home: None,
        };
        let app = self.clone();
        let admitted = append.clone();
        let captured = bound_custody;
        let native_sender = session.to_owned();
        run_blocking_api(move || {
            let authorize = || {
                let (guard, ()) = authority.lock_with(|inner| {
                    if let Some(captured) = &captured {
                        captured
                            .validate_locked(inner, &native_sender)
                            .map_err(|error| relay_store_error(&error.message))?;
                    }
                    Ok(())
                })?;
                Ok(guard)
            };
            let result = if let Some(scope) = captured
                .as_ref()
                .and_then(|captured| captured.sender_scope.as_ref())
            {
                app.mailbox_store.pin_mailbox_relay_with_test_scope(
                    &admitted,
                    &peer,
                    Some(scope),
                    authorize,
                )
            } else {
                app.mailbox_store
                    .pin_mailbox_relay(&admitted, &peer, authorize)
            };
            result.map_err(mailbox_api_error)
        })
        .await?;
        let receipt: MailboxAppendReceipt = self
            .call_native_mailbox_home(
                &sender.principal,
                &conversation,
                MailboxRelayOperation::Send {
                    append: append.clone(),
                },
            )
            .await?;
        let authority = MailboxRelayAuthority {
            app: self.clone(),
            lease,
            native: vec![sender.principal.clone()],
            home: None,
        };
        let app = self.clone();
        let settled = receipt.clone();
        run_blocking_api(move ||app.mailbox_store.settle_mailbox_relay(&append,&settled,||authority.lock()).map_err(mailbox_api_error)).await
            .map_err(|_|federation_mailbox_unknown_outcome(StatusCode::SERVICE_UNAVAILABLE,
                "native mailbox append replied but its local outcome remains unconfirmed; retry identical request/key"))?;
        Ok(Some(public_mailbox_relay_receipt(
            &conversation.home,
            receipt,
        )?))
    }

    pub(crate) async fn list_native_mailbox_relays(
        &self,
        session: &str,
    ) -> Result<MailboxRelayListing, ApiError> {
        let actor = match self.native_mailbox_relay_descriptor(session) {
            Ok(descriptor) => descriptor.principal,
            Err(_) => return Ok(MailboxRelayListing::default()), // standalone roots need no federation identity
        };
        let app = self.clone();
        let captured = actor.clone();
        let conversations = run_blocking_api(move || {
            app.mailbox_store
                .mailbox_relay_conversations(&captured)
                .map_err(mailbox_api_error)
        })
        .await?;
        let mut homes = HashSet::new();
        let mut summaries = Vec::new();
        let mut unavailable_relay_homes = Vec::new();
        for conversation in conversations {
            if !homes
                .insert(serde_json::to_string(&conversation.home).expect("mailbox home serializes"))
            {
                continue;
            }
            let local_home = conversation.home.host == actor.host;
            let rows: Result<Vec<MailboxRelaySummary>, ApiError> = self
                .call_native_mailbox_home(
                    &actor,
                    &conversation,
                    MailboxRelayOperation::List {
                        actor: actor.clone(),
                        home: conversation.home.clone(),
                    },
                )
                .await;
            let rows = match rows {
                Ok(rows) => rows,
                Err(error) if !local_home => {
                    // Absence of a current remote result is neither empty
                    // history nor zero unread mail. Keep that home's error
                    // separate from authoritative local summaries.
                    unavailable_relay_homes.push(MailboxRelayUnavailableHome {
                        home: conversation.home.clone(),
                        availability: "unavailable_unverified",
                        status: error.status.as_u16(),
                        error: error.message,
                    });
                    continue;
                }
                Err(error) => return Err(error), // local corruption/ownership is not peer offline
            };
            for row in rows {
                row.conversation.require_home(&conversation.home)?;
                row.conversation.require_member(&actor)?;
                // Local history already resolved this association in this store.
                if !local_home {
                    let names = row.participant_names();
                    let app = self.clone();
                    let saved = row.conversation.clone();
                    let mailbox = row.summary.id.clone();
                    run_blocking_api(move || {
                        app.mailbox_store
                            .remember_mailbox_relay(&saved, &mailbox, &names, || Ok(()))
                            .map_err(mailbox_api_error)
                    })
                    .await?;
                }
                summaries.push(public_mailbox_relay_summary(
                    &conversation.home,
                    row.summary,
                )?);
            }
        }
        Ok(MailboxRelayListing {
            mailboxes: summaries,
            unavailable_relay_homes,
            unavailable_central_domain: None,
            unavailable_prior_domains: Vec::new(),
        })
    }

    pub(crate) fn missing_native_mailbox_relay_association(
        &self,
        actor: &MailboxRelayPrincipal,
        mailbox: &str,
    ) -> ApiError {
        // Only live membership for this caller distinguishes missing metadata
        // from an unknown locator. It cannot authorize a read or an ACK.
        match self
            .mailbox_store
            .has_native_relay_mailbox_participant(actor, mailbox)
        {
            Ok(true) => native_mailbox_home_association_missing(),
            Ok(false) => unknown_native_mailbox_locator(),
            Err(error) => mailbox_api_error(error),
        }
    }

    fn remote_native_mailbox_recovery_peer(
        &self,
        actor: &MailboxRelayPrincipal,
        locator: &MailboxRelayLocator,
    ) -> Result<(Arc<FederationPeerHandle>, FederationLinkLease), ApiError> {
        // A locator alone grants no new topology or membership. Distinguish an
        // unsupported home from a configured connection that can reconnect.
        let peer = self.federation_peer_snapshot(&locator.home.host.host_id)?;
        if peer.local != actor.host
            || peer.peer != locator.home.host
            || peer.central != locator.home.host
            || peer.local_role != FederationRole::Satellite
        {
            return Err(ApiError::conflict(
                "native mailbox recovery requires its configured central home; retry alone will not change that configuration",
            ));
        }
        let handle = self
            .federation_peer_handle(&locator.home.host.host_id)
            .ok_or_else(|| ApiError::conflict(NATIVE_MAILBOX_RELAY_RECOVERY_PEER_UNAVAILABLE))?;
        let lease = handle.channel.current_lease()?;
        lease.with_current(self, |_, peer| {
            if peer.local != actor.host
                || peer.peer != locator.home.host
                || peer.central != locator.home.host
                || peer.local_role != FederationRole::Satellite
            {
                return Err(ApiError::conflict(
                    "native mailbox recovery requires its configured central home",
                ));
            }
            Ok(())
        })?;
        Ok((handle, lease))
    }

    async fn find_remote_native_mailbox_relay_association(
        &self,
        actor: &MailboxRelayPrincipal,
        locator: &MailboxRelayLocator,
    ) -> Result<(FederationLinkLease, MailboxRelaySummary), ApiError> {
        let (handle, lease) = self.remote_native_mailbox_recovery_peer(actor, locator)?;
        let rows: Vec<MailboxRelaySummary> = self
            .request_mailbox_relay(
                &handle,
                &lease,
                MailboxRelayOperation::List {
                    actor: actor.clone(),
                    home: locator.home.clone(),
                },
            )
            .await?;
        let row = rows
            .into_iter()
            .find(|row| row.summary.id == locator.id)
            .ok_or_else(unknown_native_mailbox_locator)?;
        row.conversation.require_home(&locator.home)?;
        row.conversation.require_member(actor)?;
        Ok((lease, row))
    }

    pub(crate) async fn recover_native_mailbox_relay_association(
        &self,
        actor: &MailboxRelayPrincipal,
        locator: &MailboxRelayLocator,
    ) -> Result<MailboxRelayConversation, ApiError> {
        if locator.home.host == actor.host {
            if locator.home.store_id != actor.store_id {
                return Err(unknown_native_mailbox_locator());
            }
            let app = self.clone();
            let actor = actor.clone();
            let mailbox = locator.id.clone();
            return run_blocking_api(move || {
                Err(app.missing_native_mailbox_relay_association(&actor, &mailbox))
            })
            .await;
        }
        let (lease, row) = self
            .find_remote_native_mailbox_relay_association(actor, locator)
            .await
            .map_err(mailbox_relay_page_unavailable)?;
        let names = row.participant_names();
        let conversation = row.conversation;
        let authority = MailboxRelayAuthority {
            app: self.clone(),
            lease,
            native: vec![actor.clone()],
            home: None,
        };
        let app = self.clone();
        let saved = conversation.clone();
        let mailbox = locator.id.clone();
        run_blocking_api(move || {
            app.mailbox_store
                .remember_mailbox_relay(&saved, &mailbox, &names, || authority.lock())
                .map_err(|error| {
                    let error = mailbox_api_error(error);
                    if mailbox_relay_recovery_link_changed(&error) {
                        mailbox_relay_page_unavailable(error)
                    } else {
                        error
                    }
                })
        })
        .await?;
        Ok(conversation)
    }
    pub(crate) async fn read_native_mailbox_relay(
        &self,
        session: &str,
        locator: MailboxRelayLocator,
        request: ReadMailboxRequest,
    ) -> Result<MailboxReadResponse, ApiError> {
        if request.read_key.is_some() {
            return Err(ApiError::bad_request(
                "native relay read uses an issued receipt, not a central-domain readKey",
            ));
        }
        let actor = self.native_mailbox_relay_descriptor(session)?.principal;
        let remote_home = locator.home.host != actor.host;
        let app = self.clone();
        let captured = actor.clone();
        let mailbox = locator.id.clone();
        let conversation = run_blocking_api(move || {
            app.mailbox_store
                .mailbox_relay_association(&captured, &mailbox)
                .map_err(mailbox_relay_locator_lookup_error)
        })
        .await?;
        let conversation = match conversation {
            Some(conversation) => conversation,
            None => {
                self.recover_native_mailbox_relay_association(&actor, &locator)
                    .await?
            }
        };
        conversation.require_home(&locator.home)?;
        let mut page: MailboxReadResponse = self
            .call_native_mailbox_home(
                &actor,
                &conversation,
                MailboxRelayOperation::Read {
                    actor: actor.clone(),
                    conversation: conversation.clone(),
                    mailbox_id: locator.id,
                    after_sequence: request.after_sequence,
                    limit: request.limit,
                    issue_receipt: request.issue_receipt,
                },
            )
            .await
            .map_err(|error| {
                if remote_home {
                    mailbox_relay_page_unavailable(error)
                } else {
                    error
                }
            })?;
        page.messages = page
            .messages
            .into_iter()
            .map(|message| public_mailbox_relay_message(&locator.home, message))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(page)
    }

    pub(crate) async fn read_native_mailbox_relay_message(
        &self,
        session: &str,
        locator: MailboxRelayLocator,
    ) -> Result<MailboxMessage, ApiError> {
        let app = self.clone();
        let session = session.to_owned();
        let (actor, conversations) = run_blocking_api(move || {
            let actor = app.native_mailbox_relay_descriptor(&session)?.principal;
            let conversations = app
                .mailbox_store
                .mailbox_relay_conversations(&actor)
                .map_err(mailbox_api_error)?;
            Ok((actor, conversations))
        })
        .await?;
        let conversation = conversations
            .iter()
            .find(|conversation| conversation.home == locator.home)
            .cloned()
            .ok_or_else(|| ApiError::not_found("native mailbox home membership not found"))?;
        // Only a remote home can leave the current status unavailable; a
        // local home's errors are this host's own.
        let remote_home = conversation.home.host != actor.host;
        let mut message: MailboxMessage = self
            .call_native_mailbox_home(
                &actor,
                &conversation,
                MailboxRelayOperation::ReadMessage {
                    actor: actor.clone(),
                    home: locator.home.clone(),
                    message_id: locator.id.clone(),
                },
            )
            .await
            .map_err(|error| {
                if remote_home {
                    mailbox_relay_current_status_unavailable(error)
                } else {
                    error
                }
            })?;
        if message.id != locator.id {
            return Err(ApiError::conflict(
                "native mailbox exact read returned another message",
            ));
        }
        self.attach_native_mailbox_relay_progress(
            &actor,
            &locator.home,
            &conversations,
            &mut message,
        )
        .await;
        // The target observation adds an await after the home read's fence.
        let app = self.clone();
        run_blocking_api(move || app.mailbox_relay_current_native(&actor)).await?;
        public_mailbox_relay_message(&locator.home, message)
    }

    pub(crate) async fn acknowledge_native_mailbox_relay(
        &self,
        session: &str,
        locator: MailboxRelayLocator,
        request: AcknowledgeMailboxRequest,
    ) -> Result<MailboxSummary, ApiError> {
        if request.no_continuation {
            return Err(ApiError::bad_request(
                "noContinuation is unavailable for native relay mailboxes; keep the owed continuation",
            ));
        }
        let (Some(receipt), None, None) = (
            request.receipt,
            request.expected_processed_through,
            request.processed_through,
        ) else {
            return Err(ApiError::bad_request(
                "native relay acknowledgement requires only the unchanged issued receipt",
            ));
        };
        let actor = self.native_mailbox_relay_descriptor(session)?.principal;
        let app = self.clone();
        let captured = actor.clone();
        let mailbox = locator.id.clone();
        let local_home = locator.home.host == actor.host;
        let at_local_store = local_home && locator.home.store_id == actor.store_id;
        let conversation = run_blocking_api(move || {
            let association = app
                .mailbox_store
                .mailbox_relay_association(&captured, &mailbox)
                .map_err(mailbox_relay_locator_lookup_error)?;
            if association.is_none() && at_local_store {
                return Err(app.missing_native_mailbox_relay_association(&captured, &mailbox));
            }
            Ok(association)
        })
        .await?;
        let conversation = match conversation {
            Some(conversation) => conversation,
            None if local_home => return Err(unknown_native_mailbox_locator()),
            None => {
                // Confirm absence at the home without saving an association
                // or acknowledging anything on the strength of this lookup.
                let (handle, lease) = self.remote_native_mailbox_recovery_peer(&actor, &locator)?;
                self.request_mailbox_relay::<()>(
                    &handle,
                    &lease,
                    MailboxRelayOperation::LookupMailbox {
                        actor,
                        home: locator.home,
                        mailbox_id: locator.id,
                    },
                )
                .await?;
                return Err(ApiError::not_found(
                    "native mailbox association not found on this satellite; try reading the same mailbox locator to recover its route, then retry the unchanged receipt",
                ));
            }
        };
        conversation.require_home(&locator.home)?;
        let summary: MailboxSummary = self
            .call_native_mailbox_home(
                &actor,
                &conversation,
                MailboxRelayOperation::Acknowledge {
                    actor: actor.clone(),
                    conversation: conversation.clone(),
                    mailbox_id: locator.id.clone(),
                    receipt,
                },
            )
            .await?;
        let through = summary
            .participants
            .iter()
            .find(|participant| participant.session_id == actor.participant_key())
            .ok_or_else(|| ApiError::conflict("native mailbox acknowledgement caller missing"))?
            .processed_through;
        let app = self.clone();
        let owned = session.to_owned();
        let refreshed = locator.clone();
        if let Err(error) = run_blocking_api(move || {
            app.refresh_native_mailbox_relay_acknowledgement(&owned, &refreshed, through)
                .map_err(mailbox_api_error)
        })
        .await
        {
            eprintln!(
                "native mailbox acknowledgement committed; wake refresh remains pending: {}",
                error.message
            );
        }
        public_mailbox_relay_summary(&locator.home, summary)
    }
}
