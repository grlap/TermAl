// The mailbox HTTP handlers: send, submit a delegation review result, list
// (with federation availability), read a page, read one message and
// acknowledge, with the mailbox id checks and the mapping of store errors
// to API errors. Does not own the routes (main.rs) or the store operations
// the handlers call. New file, split from mailboxes.rs.

use crate::api::{api_json_rejection, run_blocking_api};
use crate::federation_delivery_routes::SendMailboxApiRequest;
use crate::federation_identity::FEDERATION_STALE_AUTHORITY;
use crate::federation_mailbox_bridge::mailbox_reference_handle;
use crate::federation_mailbox_local_history::OriginalMailboxLookup;
use crate::federation_mailbox_namespace::NativeMailboxNamespace;
use crate::federation_mailbox_protocol::{
    FederationMailboxOperation, federation_mailbox_root_locked,
};
use crate::mailbox_relay_protocol::MailboxRelayLocator;
use crate::mailbox_relay_routes::{
    MailboxRelayListing, MailboxRelayUnavailableDomain, MailboxUnavailablePriorDomain,
};
use crate::mailboxes::current_status::mailbox_current_status_unavailable;
use crate::mailboxes::store_rows::mailbox_participant_retired_during_read;
use crate::mailboxes::{
    AcknowledgeMailboxRequest, MailboxAppendReceipt, MailboxMessage, MailboxReadResponse,
    MailboxStoreError, MailboxStoreErrorKind, MailboxSummary, ReadMailboxRequest,
};
use crate::output_encoding::Json;
use crate::state::AppState;
use crate::wire::{ApiError, ApiErrorKind, SubmitDelegationReviewResultRequest};
use anyhow::Result;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) async fn send_mailbox_message(
    AxumPath(sender_session_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(request): Json<SendMailboxApiRequest>,
) -> Result<(StatusCode, Json<MailboxAppendReceipt>), ApiError> {
    let test_request = request.test_request;
    let request = request.message;
    let custody = if let Some(test_request) = test_request {
        let app = state.clone();
        let sender = sender_session_id.clone();
        let key = request.idempotency_key.clone();
        run_blocking_api(move || {
            app.prepare_mailbox_test_request(&sender, &key, Some(&test_request))
        })
        .await?
    } else {
        None
    };
    if let Some(receipt) = state
        .replay_original_native_mailbox_send(
            &sender_session_id,
            &request,
            custody.as_ref().map(|captured| &captured.payload),
        )
        .await?
    {
        return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
    }
    let relay = if custody.is_some() {
        state
            .send_native_mailbox_relay_with_test_custody(
                &sender_session_id,
                &request,
                custody.as_ref(),
            )
            .await?
    } else {
        state
            .send_native_mailbox_relay(&sender_session_id, &request)
            .await?
    };
    if let Some(receipt) = relay {
        return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
    }
    if !matches!(
        mailbox_reference_handle(&request.target_session_id),
        Ok(None)
    ) {
        return Err(ApiError::not_found(
            "mailbox reference requires explicit resolution",
        ));
    }
    if let Some(target) = state.local_native_mailbox_target(&request.target_session_id)? {
        let app = state.clone();
        let native = sender_session_id.clone();
        let key = request.idempotency_key.clone();
        let retained_domain = run_blocking_api(move || {
            let creation = {
                let inner = app.inner.lock().expect("state mutex poisoned");
                federation_mailbox_root_locked(&inner, &native)?
                    .federation_native_creation_id
                    .clone()
            };
            app.mailbox_store
                .native_sender_has_domain_intent(&native, &creation, &key)
                .map_err(mailbox_api_error)
        })
        .await?;
        // A retained domain intent owns its key; a local spelling cannot
        // turn its retry into a new native append, including during an outage.
        if !retained_domain {
            let mut request = request;
            request.target_session_id = target;
            let receipt = run_blocking_api(move || {
                state.append_native_mailbox_message_with_test_custody(
                    &sender_session_id,
                    request,
                    NativeMailboxNamespace::Local,
                    custody,
                )
            })
            .await?;
            return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
        }
    }
    state
        .ensure_automatic_mailbox_participation(&sender_session_id, false)
        .await?;
    if state
        .federation_mailbox_actor_if_bound(&sender_session_id)?
        .is_some()
    {
        if custody.is_some() {
            return Err(ApiError::conflict(
                "producer_unsupported: typed test requests require native mailbox custody",
            ));
        }
        if request
            .class
            .as_deref()
            .is_some_and(|class| class != "routine")
        {
            return Err(ApiError::bad_request(
                "durable mailboxes currently support only class `routine`",
            ));
        }
        let receipt: MailboxAppendReceipt = state
            .federation_mailbox_operation(
                &sender_session_id,
                FederationMailboxOperation::Send {
                    target: request.target_session_id,
                    message: request.message,
                    key: request.idempotency_key,
                    topic: request.topic,
                    state_stamp: request.state_stamp,
                },
            )
            .await?;
        return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
    }
    let receipt = run_blocking_api(move || {
        state.append_native_mailbox_message_with_test_custody(
            &sender_session_id,
            request,
            NativeMailboxNamespace::Standalone,
            custody,
        )
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())))
}

pub(crate) async fn submit_delegation_review_result(
    AxumPath(child_session_id): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<SubmitDelegationReviewResultRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MailboxAppendReceipt>), ApiError> {
    let Json(request) =
        request.map_err(|rejection| api_json_rejection("delegation review result", rejection))?;
    let receipt =
        run_blocking_api(move || state.submit_delegation_review_result(&child_session_id, request))
            .await?;
    // No receipt line here: its only reader is the delegated child, and the
    // line's exact-read action is for root sessions.
    Ok((StatusCode::ACCEPTED, Json(receipt)))
}

#[cfg(test)]
pub(crate) async fn list_mailboxes(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<Vec<MailboxSummary>>, ApiError> {
    Ok(Json(
        list_mailboxes_with_availability(&session_id, &state)
            .await?
            .mailboxes,
    ))
}

pub(crate) async fn list_mailboxes_api(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let listing = list_mailboxes_with_availability(&session_id, &state).await?;
    if query
        .get("includeRelayAvailability")
        .is_some_and(|value| value == "true")
    {
        return Ok(Json(listing).into_response());
    }
    let unavailable = listing.unavailable_relay_homes.len();
    let unavailable_domain = listing.unavailable_central_domain.is_some();
    let unavailable_prior = listing.unavailable_prior_domains.len();
    let mut response = Json(listing.mailboxes).into_response();
    if unavailable > 0 {
        response.headers_mut().insert(
            "x-termal-unavailable-relay-homes",
            unavailable
                .to_string()
                .parse()
                .map_err(|_| ApiError::internal("invalid relay availability header"))?,
        );
    }
    if unavailable_domain {
        response.headers_mut().insert(
            "x-termal-unavailable-central-domain",
            axum::http::HeaderValue::from_static("1"),
        );
    }
    if unavailable_prior > 0 {
        response.headers_mut().insert(
            "x-termal-unavailable-prior-domains",
            unavailable_prior
                .to_string()
                .parse()
                .map_err(|_| ApiError::internal("invalid prior domain availability header"))?,
        );
    }
    if unavailable > 0 || unavailable_domain || unavailable_prior > 0 {
        response.headers_mut().insert(
            "link",
            axum::http::HeaderValue::from_static(
                "<?includeRelayAvailability=true>; rel=\"mailbox-availability\"",
            ),
        );
    }
    Ok(response)
}

pub(crate) async fn list_mailboxes_with_availability(
    session_id: &str,
    state: &AppState,
) -> Result<MailboxRelayListing, ApiError> {
    let worker = state.clone();
    let native = session_id.to_owned();
    let mut local = run_blocking_api(move || {
        worker.ensure_mailbox_session_active(&native)?;
        worker
            .mailbox_store
            .list_for_session(&native)
            .map_err(mailbox_api_error)
    })
    .await?;
    let mut relays = state.list_native_mailbox_relays(session_id).await?;
    // Original native ownership is selected before any domain request. It is
    // separate history, never a fallback for a refused central operation.
    relays.mailboxes.append(&mut local);
    let participation = state
        .ensure_automatic_mailbox_participation(session_id, false)
        .await;
    relays.unavailable_prior_domains = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let root = &inner.sessions[index];
        root.federation_retired_automatic_mailbox_bindings.iter().map(|binding| MailboxUnavailablePriorDomain {
            central: binding.central.clone(), participant_id: binding.participant_key(),
            reason: "automatic mailbox route superseded; original domain mail and issued receipts are retained but unavailable to the replacement identity",
        }).collect()
    };
    if let Err(error) = participation {
        let central = state
            .inner
            .lock()
            .expect("state mutex poisoned")
            .preferences
            .federation
            .central
            .clone()
            .ok_or_else(|| ApiError::conflict(FEDERATION_STALE_AUTHORITY))?;
        relays.unavailable_central_domain = Some(MailboxRelayUnavailableDomain {
            central,
            availability: "unavailable_unverified",
            status: error.status.as_u16(),
            error: error.message,
        });
        return Ok(relays);
    }
    let bound_central = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let binding = inner
            .find_session_index(session_id)
            .and_then(|index| inner.sessions[index].mailbox_binding());
        if binding.is_some() {
            federation_mailbox_root_locked(&inner, session_id)?;
        }
        binding.map(|binding| binding.central.clone())
    };
    if let Some(central) = bound_central {
        let domain: Result<Vec<MailboxSummary>, ApiError> = state
            .federation_mailbox_operation(session_id, FederationMailboxOperation::List)
            .await;
        match domain {
            Ok(mut summaries) => {
                summaries.append(&mut relays.mailboxes);
                relays.mailboxes = summaries;
            }
            Err(error) => {
                // A domain binding is not authority over separate relay history.
                // Preserve its refusal explicitly, with no standalone fallback,
                // invented domain summary or weakened domain authorization.
                relays.unavailable_central_domain = Some(MailboxRelayUnavailableDomain {
                    central,
                    availability: "unavailable_unverified",
                    status: error.status.as_u16(),
                    error: error.message,
                });
            }
        }
        return Ok(relays);
    }
    Ok(relays)
}

/// The most characters, after escaping, of a received mailbox id that an
/// error message repeats.
const MAILBOX_ID_ECHO_CHARS: usize = 96;

/// The received mailbox id as an error message shows it: quoted, with control
/// and format characters escaped, and cut on a whole escape sequence once the
/// shown text would exceed `MAILBOX_ID_ECHO_CHARS`, with the received length
/// in characters stated.
pub(crate) fn mailbox_id_echo(id: &str) -> String {
    let mut shown = String::new();
    let mut shown_chars = 0;
    for escaped in id.chars().map(char::escape_debug) {
        if shown_chars + escaped.len() > MAILBOX_ID_ECHO_CHARS {
            return format!("\"{shown}\"… ({} characters)", id.chars().count());
        }
        shown_chars += escaped.len();
        shown.extend(escaped);
    }
    format!("\"{shown}\"")
}

/// Decodes a relay locator as `MailboxRelayLocator::decode` does, and adds the
/// received value, escaped and bounded, to its refusal of a malformed one.
fn decode_mailbox_relay_locator(id: &str) -> Result<Option<MailboxRelayLocator>, ApiError> {
    MailboxRelayLocator::decode(id, false).map_err(|mut error| {
        error.message = format!("{}: mailboxId {}", error.message, mailbox_id_echo(id));
        error
    })
}

/// Refuses, before any lookup, a mailbox id other than the shape the store
/// mints: "mailbox-" followed by a canonical lowercase UUID. Relay locators
/// are decoded before this check. A malformed id would otherwise surface as
/// a bare "mailbox not found" that hides what was received. Every canonical
/// id passes, the nil UUID included, so its lookup result is unchanged.
fn require_canonical_mailbox_id(id: &str) -> Result<(), ApiError> {
    let canonical = id
        .strip_prefix("mailbox-")
        .is_some_and(|text| Uuid::parse_str(text).is_ok_and(|parsed| parsed.to_string() == text));
    if canonical {
        return Ok(());
    }
    Err(ApiError::bad_request(format!(
        "mailboxId {} is not a mailbox id: expected \"mailbox-\" followed by a lowercase UUID, exactly as the mailbox listing shows it",
        mailbox_id_echo(id)
    )))
}

pub(crate) async fn read_mailbox(
    AxumPath((session_id, mailbox_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<ReadMailboxRequest>,
) -> Result<Json<MailboxReadResponse>, ApiError> {
    if let Some(locator) = decode_mailbox_relay_locator(&mailbox_id)? {
        return state
            .read_native_mailbox_relay(&session_id, locator, request)
            .await
            .map(Json);
    }
    require_canonical_mailbox_id(&mailbox_id)?;
    let original = state
        .lookup_original_mailbox_resource(&session_id, &mailbox_id, false)
        .await?;
    if original != OriginalMailboxLookup::Member
        && state
            .federation_mailbox_actor_if_bound(&session_id)?
            .is_some()
    {
        return state
            .read_federation_mailbox(
                &session_id,
                mailbox_id.clone(),
                request.after_sequence,
                request.limit,
                request.issue_receipt,
                request.read_key,
            )
            .await
            .map(Json)
            .map_err(|error| {
                state.describe_mailbox_route_miss(error, "read", &session_id, &mailbox_id, original)
            });
    }
    if request.read_key.is_some() {
        return Err(ApiError::conflict(
            "readKey requires its original central mailbox binding; no local fallback",
        ));
    }
    let messages = run_blocking_api(move || {
        state.ensure_mailbox_session_active(&session_id)?;
        let turn = state.mailbox_coverage_turn(&session_id);
        let page = state
            .mailbox_store
            .read_range_with_issuance(
                &session_id,
                &mailbox_id,
                request.after_sequence,
                request.limit,
                request.issue_receipt,
            )
            .map_err(mailbox_api_error)?;
        if request.issue_receipt {
            state.observe_mailbox_coverage_read(&session_id, &mailbox_id, turn, &page);
        }
        Ok(page)
    })
    .await?;
    Ok(Json(messages))
}

pub(crate) async fn read_mailbox_message(
    AxumPath((session_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<MailboxMessage>, ApiError> {
    if let Some(locator) = MailboxRelayLocator::decode(&message_id, true)? {
        // The relay read says itself when its remote home cannot answer.
        return state
            .read_native_mailbox_relay_message(&session_id, locator)
            .await
            .map(Json);
    }
    if state
        .lookup_original_mailbox_resource(&session_id, &message_id, true)
        .await?
        != OriginalMailboxLookup::Member
        && state
            .federation_mailbox_actor_if_bound(&session_id)?
            .is_some()
    {
        let mut message: MailboxMessage = state
            .federation_mailbox_operation(
                &session_id,
                FederationMailboxOperation::ReadMessage { message_id },
            )
            .await
            .map_err(mailbox_current_status_unavailable)?;
        // A domain message names its recipient by its domain principal; when
        // that recipient is a session on this host, its pause reason is ours
        // to show, as on the local path below.
        if message.current_status.is_some() {
            let target = message.target_session_id.clone();
            let reason = run_blocking_api(move || {
                Ok(state.local_queue_pause_reason_for_participant(&target))
            })
            .await?;
            if let Some(status) = message.current_status.as_mut() {
                status.recipient_queue_pause = reason;
            }
        }
        return Ok(Json(message));
    }
    let message = run_blocking_api(move || {
        state.ensure_mailbox_session_active(&session_id)?;
        let mut message = state
            .mailbox_store
            .read_message(&session_id, &message_id)
            .map_err(mailbox_api_error)?;
        if let Some(status) = message.current_status.as_mut() {
            status.recipient_queue_pause =
                state.local_queue_pause_reason(&message.target_session_id);
        }
        Ok(message)
    })
    .await?;
    Ok(Json(message))
}

pub(crate) async fn acknowledge_mailbox(
    AxumPath((session_id, mailbox_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<AcknowledgeMailboxRequest>,
) -> Result<Json<MailboxSummary>, ApiError> {
    if let Some(locator) = decode_mailbox_relay_locator(&mailbox_id)? {
        return state
            .acknowledge_native_mailbox_relay(&session_id, locator, request)
            .await
            .map(Json);
    }
    require_canonical_mailbox_id(&mailbox_id)?;
    let original = state
        .lookup_original_mailbox_resource(&session_id, &mailbox_id, false)
        .await?;
    if original != OriginalMailboxLookup::Member
        && state
            .federation_mailbox_actor_if_bound(&session_id)?
            .is_some()
    {
        if request.no_continuation {
            return Err(ApiError::bad_request(
                "noContinuation is unavailable for central-domain mailboxes; acknowledge the receipt without it and keep the continuation",
            ));
        }
        let (Some(receipt), None, None) = (
            request.receipt,
            request.expected_processed_through,
            request.processed_through,
        ) else {
            return Err(ApiError::bad_request(
                "central domain acknowledgement requires only the unchanged issued receipt",
            ));
        };
        return state
            .federation_mailbox_operation(
                &session_id,
                FederationMailboxOperation::Acknowledge {
                    mailbox_id: mailbox_id.clone(),
                    receipt,
                },
            )
            .await
            .map(Json)
            .map_err(|error| {
                state.describe_mailbox_route_miss(
                    error,
                    "acknowledge",
                    &session_id,
                    &mailbox_id,
                    original,
                )
            });
    }
    let summary = run_blocking_api(move || {
        state.ensure_mailbox_session_active(&session_id)?;
        if request.no_continuation && request.receipt.is_none() {
            return Err(ApiError::bad_request(
                "noContinuation requires a receipt acknowledgement",
            ));
        }
        let turn = state.mailbox_coverage_turn(&session_id);
        match (
            request.receipt,
            request.expected_processed_through,
            request.processed_through,
        ) {
            (Some(receipt), None, None) => {
                let (summary, receipt_through) = state
                    .mailbox_store
                    .acknowledge_page_with_declaration(
                        &session_id,
                        &mailbox_id,
                        &receipt,
                        request
                            .no_continuation
                            .then(|| turn.as_ref().map_or(0, |t| t.generation)),
                    )
                    .map_err(mailbox_api_error)?;
                state.observe_mailbox_coverage_ack(
                    &session_id,
                    &mailbox_id,
                    turn,
                    &receipt,
                    receipt_through,
                    request.no_continuation,
                );
                let through = summary
                    .participants
                    .iter()
                    .find(|participant| participant.session_id == session_id)
                    .map(|participant| participant.processed_through)
                    .unwrap_or(0);
                if let Err(err) =
                    state.refresh_acknowledged_mailbox_wakeups(&session_id, &mailbox_id, through)
                {
                    eprintln!("mailbox> receipt committed but wake refresh failed: {err:#}");
                }
                Ok(summary)
            }
            (None, Some(expected), Some(through)) => state
                .acknowledge_mailbox_and_refresh_covered_wakeups(
                    &session_id,
                    &mailbox_id,
                    expected,
                    through,
                )
                .map_err(mailbox_api_error),
            _ => Err(ApiError::bad_request(
                "Supply receipt OR both expectedProcessedThrough and processedThrough",
            )),
        }
    })
    .await?;
    Ok(Json(summary))
}

pub(crate) fn mailbox_api_error(err: anyhow::Error) -> ApiError {
    if let Some(mailbox_error) = err.downcast_ref::<MailboxStoreError>() {
        if mailbox_error.writer_admission {
            return ApiError::from_status(
                StatusCode::SERVICE_UNAVAILABLE,
                mailbox_error.message.clone(),
            )
            .with_kind(ApiErrorKind::FederationMailboxWriterAdmission);
        }
        return match mailbox_error.kind {
            MailboxStoreErrorKind::Validation => {
                ApiError::bad_request(mailbox_error.message.clone())
            }
            MailboxStoreErrorKind::Conflict => ApiError::conflict(mailbox_error.message.clone()),
            MailboxStoreErrorKind::NotFound => ApiError::not_found(mailbox_error.message.clone()),
            MailboxStoreErrorKind::ParticipantRetiredDuringRead => {
                mailbox_participant_retired_during_read(false)
            }
            MailboxStoreErrorKind::Retryable => ApiError::from_status(
                StatusCode::SERVICE_UNAVAILABLE,
                mailbox_error.message.clone(),
            ),
            MailboxStoreErrorKind::Capacity => {
                ApiError::from_status(StatusCode::TOO_MANY_REQUESTS, mailbox_error.message.clone())
            }
        };
    }
    ApiError::internal(format!("mailbox operation failed: {err:#}"))
}
