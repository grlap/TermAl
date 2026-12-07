// Owns MAC-first request admission and authenticated responses/refusals.
// Does not grant membership or select peers from payloads. Split from federation_listener.rs.

use crate::api::run_blocking_api;
use crate::federation_control_settings::FederationControlSettings;
use crate::federation_crypto::{
    FEDERATION_FRAME_LIMIT, FEDERATION_MAC_HEADER, federation_auth_refused, federation_mac,
    federation_verify_mac,
};
use crate::federation_entrypoints_protocol::federation_binding_unknown_outcome;
use crate::federation_executor_outcomes::FEDERATION_EXECUTOR_OUTCOME_ROUTE;
use crate::federation_executor_protocol::FEDERATION_EXECUTOR_WAKE_ROUTE;
use crate::federation_http_mac::{
    federation_check_request_headers, federation_http_representation, federation_mac_header,
    federation_parse_mac, federation_response_representation,
};
use crate::federation_identity::FederationRole;
use crate::federation_link::{
    FEDERATION_AUTHORITY_HEADER, FEDERATION_INCARNATION_HEADER, FederationLinkLease,
};
use crate::federation_listener::{FederationAuthenticatedPeer, FederationListenerState};
use crate::federation_mailbox_errors::federation_mailbox_unknown_response;
use crate::federation_mailbox_protocol::{
    FEDERATION_MAILBOX_REQUEST_BYTES, FEDERATION_MAILBOX_RESPONSE_BYTES, FederationMailboxRequest,
};
use crate::federation_mailbox_rpc::federation_mailbox_unknown_outcome;
use crate::federation_prompt_policy_rpc::{
    FEDERATION_PROMPT_POLICY_REQUEST_BYTES, FEDERATION_PROMPT_POLICY_ROUTE,
    federation_prompt_policy_unknown_outcome,
};
use crate::federation_protocol::FederationRequestAuthority;
use crate::host_utilization;
use crate::mailbox_relay_errors::{
    MailboxRelayHomeRpcStage, MailboxRelayPhaseTrace, MailboxRelayWriterAdmissionRefusal,
    mailbox_relay_diagnostic_metadata, mailbox_relay_refusal_body,
    mailbox_relay_writer_admission_body,
};
use crate::mailbox_relay_protocol::MAILBOX_RELAY_RPC_ROUTE;
use crate::output_encoding::{
    MAX_ENCODED_OUTPUT_BYTES, bound_finite_http_response_with_limit, restore_output_failure,
};
use crate::remote_prompt_projection::REMOTE_PROMPT_STATUS_BYTES;
use crate::wire::ApiError;
use anyhow::Result;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use std::time::Duration;

// One unchanged five-second request budget includes body admission,
// authority, dispatch and bounded response collection. Mailbox handler expiry
// is an authenticated unknown outcome, not evidence of transport failure.
pub(crate) const FEDERATION_HANDLER_DEADLINE: Duration = Duration::from_secs(5);

/// The fields of the one bounded line written when a relay or mailbox
/// request's deadline expires: route, relay operation and request id, and the
/// phase it was still waiting in; never a payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FederationDeadlineExpiry {
    pub(crate) route: &'static str,
    pub(crate) operation: &'static str,
    pub(crate) request_id: String,
    pub(crate) phase: &'static str,
}

impl FederationDeadlineExpiry {
    fn write(self, control: &FederationControlSettings) {
        eprintln!(
            "federation request deadline expired route={} operation={} requestId={} phase={} deadlineMs={}",
            self.route,
            self.operation,
            self.request_id,
            self.phase,
            FEDERATION_HANDLER_DEADLINE.as_millis(),
        );
        #[cfg(test)]
        control
            .deadline_expiries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(self);
        #[cfg(not(test))]
        let _ = control;
    }
}

/// Names an authenticated request for its expiry line.
struct FederationRequestLabel {
    route: &'static str,
    // The shared relay body; its correlation fields are read only on expiry.
    relay: Option<axum::body::Bytes>,
    phases: Option<Arc<MailboxRelayPhaseTrace>>,
    // One request writes at most one expiry line.
    written: std::cell::Cell<bool>,
}

impl FederationRequestLabel {
    /// Writes the bounded expiry line and freezes the request's phases, so the
    /// line and the failure record name the phase the deadline hit.
    fn expired(&self, control: &FederationControlSettings) {
        // Freeze first: nothing done after the expiry, the body scan below
        // included, may move the recorded phase on.
        let phase = self
            .phases
            .as_ref()
            .and_then(|phases| phases.freeze().0)
            .map_or("-", |current| current.phase);
        self.expired_in(control, phase);
    }

    /// Writes the expiry line for a deadline met outside the traced phases,
    /// while the response body was still being collected.
    fn expired_in(&self, control: &FederationControlSettings, phase: &'static str) {
        if self.written.replace(true) {
            return;
        }
        let (operation, request_id) = self
            .relay
            .as_deref()
            .map(mailbox_relay_diagnostic_metadata)
            .unwrap_or(("-", "-".to_owned()));
        FederationDeadlineExpiry {
            route: self.route,
            operation,
            request_id,
            phase,
        }
        .write(control);
    }
}

pub(crate) async fn federation_authenticate_message(
    state: FederationListenerState,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, ApiError> {
    let deadline = tokio::time::Instant::now() + FEDERATION_HANDLER_DEADLINE;
    #[cfg(test)]
    let deadline = if state.channel.control.clock.io_deadlines {
        tokio::time::Instant::from_std(state.channel.control.clock.now())
            + FEDERATION_HANDLER_DEADLINE
    } else {
        deadline
    };
    let (mut parts, body) = request.into_parts();
    let mailbox_request =
        parts.method == axum::http::Method::POST && parts.uri.path() == "/federation/v1/mailbox";
    let relay_request =
        parts.method == axum::http::Method::POST && parts.uri.path() == MAILBOX_RELAY_RPC_ROUTE;
    let prompt_policy_request = parts.method == axum::http::Method::POST
        && parts.uri.path() == FEDERATION_PROMPT_POLICY_ROUTE;
    let executor_request = parts.method == axum::http::Method::POST
        && (parts.uri.path() == FEDERATION_EXECUTOR_WAKE_ROUTE
            || parts.uri.path() == FEDERATION_EXECUTOR_OUTCOME_ROUTE);
    let binding_request = parts.method == axum::http::Method::POST
        && matches!(
            parts.uri.path(),
            "/federation/v1/mailbox/binding" | "/federation/v1/mailbox/participation"
        );
    // The read-only outcome query is polled regularly: a slow answer is a
    // retryable refusal, never a reason to fence the pair's link.
    let outcome_request = parts.method == axum::http::Method::POST
        && parts.uri.path() == FEDERATION_EXECUTOR_OUTCOME_ROUTE;
    let telemetry_request = parts.method == axum::http::Method::GET
        && parts.uri.path() == "/federation/v1/host-utilization";
    let durable_request = mailbox_request
        || relay_request
        || binding_request
        || executor_request
        || prompt_policy_request;
    let request_limit = if prompt_policy_request {
        FEDERATION_PROMPT_POLICY_REQUEST_BYTES
    } else if executor_request {
        32 * 1024
    } else if mailbox_request || relay_request {
        FEDERATION_MAILBOX_REQUEST_BYTES
    } else {
        4096
    };
    let response_limit = if prompt_policy_request {
        REMOTE_PROMPT_STATUS_BYTES
    } else if telemetry_request {
        host_utilization::RESPONSE_BYTES
    } else if executor_request {
        32 * 1024
    } else if mailbox_request || relay_request {
        FEDERATION_MAILBOX_RESPONSE_BYTES
    } else {
        FEDERATION_FRAME_LIMIT
    };
    let route = if relay_request {
        "mailboxRelay"
    } else if mailbox_request {
        "mailbox"
    } else if prompt_policy_request {
        "promptPolicy"
    } else if outcome_request {
        "executorOutcome"
    } else if executor_request {
        "executorWake"
    } else if binding_request {
        "binding"
    } else if telemetry_request {
        "hostUtilization"
    } else {
        "other"
    };
    federation_check_request_headers(&parts.headers)?;
    let context = state.channel.security_context()?;
    let direction = if state.channel.snapshot.local_role == FederationRole::Satellite {
        "c2s"
    } else {
        "s2c"
    };
    let key = if direction == "c2s" { 0 } else { 2 };
    let (counter, tag) = federation_parse_mac(&parts.headers, &context, direction)?;
    state.channel.control.observe("requestBody", counter);
    let body = match state
        .channel
        .control
        .clock
        .timeout_at(deadline, axum::body::to_bytes(body, request_limit))
        .await
    {
        Ok(body) => body.map_err(|_| federation_auth_refused())?,
        Err(_) => {
            // Nothing of the request was read or authenticated yet, so its
            // operation and request id are unknown.
            if relay_request || mailbox_request {
                FederationDeadlineExpiry {
                    route,
                    operation: "-",
                    request_id: "-".to_owned(),
                    phase: "requestBody",
                }
                .write(&state.channel.control);
            }
            return Ok(federation_request_timeout());
        }
    };
    let target = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or(parts.uri.path());
    let representation = federation_http_representation(
        &context,
        counter,
        direction,
        parts.method.as_str(),
        target,
        &parts.headers,
        &body,
    )?;
    federation_verify_mac(&context.keys[key], &[&representation], &tag)?;
    // Bytes is shared; no operation/message-body clone or parse on success.
    let relay_body = relay_request.then(|| body.clone());
    let mailbox_intent = if mailbox_request {
        serde_json::from_slice::<FederationMailboxRequest>(&body).ok()
    } else {
        None
    };
    // Relay and mailbox requests both trace their fixed phases, so an expiry
    // names where either waited; only a relay handler marks its inner ones.
    let request_phases =
        (relay_request || mailbox_request).then(|| Arc::new(MailboxRelayPhaseTrace::default()));
    let label = FederationRequestLabel {
        route,
        relay: relay_body.clone(),
        phases: request_phases.clone(),
        written: std::cell::Cell::new(false),
    };
    let reserved = {
        let link = state
            .channel
            .state
            .lock()
            .expect("federation link mutex poisoned");
        if link
            .security
            .as_ref()
            .is_none_or(|active| !Arc::ptr_eq(active, &context))
            || link.recorded_incarnation.as_deref() != Some(context.incarnation.as_str())
        {
            return Err(federation_auth_refused());
        }
        context
            .received
            .lock()
            .expect("replay window poisoned")
            .reserve(counter)
    };
    let replay_refused = reserved.is_err();
    let mut relay_failure_stage = if replay_refused {
        MailboxRelayHomeRpcStage::ReplayCounter
    } else {
        MailboxRelayHomeRpcStage::RequestAdmission
    };
    let authority_state = state.clone();
    let authority_context = context.clone();
    let authority_headers = parts.headers.clone();
    let authority = move || -> Result<FederationLinkLease, ApiError> {
        if let Err(error) = reserved {
            // An earlier delivery of this authenticated counter may have
            // committed and lost its reply. This transport refusal settles
            // the counter, while the application key still needs recovery.
            return Err(if mailbox_request || relay_request {
                federation_mailbox_unknown_outcome(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "authenticated mailbox transport counter refused",
                )
            } else if binding_request {
                federation_binding_unknown_outcome()
            } else {
                error
            });
        }
        if authority_headers
            .get(FEDERATION_INCARNATION_HEADER)
            .and_then(|value| value.to_str().ok())
            != Some(authority_context.incarnation.as_str())
        {
            return Err(federation_auth_refused());
        }
        let header = authority_headers
            .get(FEDERATION_AUTHORITY_HEADER)
            .ok_or_else(federation_auth_refused)?;
        let authority: FederationRequestAuthority =
            serde_json::from_slice(header.as_bytes()).map_err(|_| federation_auth_refused())?;
        authority.ensure_expected(&authority_state.channel.snapshot)?;
        (authority_state.ensure_current)()?;
        authority_state
            .channel
            .lease(&authority_context.incarnation)
    };
    // The policy namespace uses the same owner checks on the blocking pool.
    // Its permit follows the job through cancellation and durable settlement.
    let admitted = if prompt_policy_request {
        let admitted = match state.channel.bound.try_acquire() {
            Err(error) => Err(error),
            Ok(permit) => {
                let permit = Arc::new(permit);
                let checked = run_blocking_api(move || {
                    let lease = authority()?;
                    Ok((lease, permit))
                });
                match state
                    .channel
                    .control
                    .clock
                    .timeout_at(deadline, checked)
                    .await
                {
                    Ok(result) => result,
                    Err(_) => Err(federation_prompt_policy_unknown_outcome()),
                }
            }
        };
        admitted.map_err(IntoResponse::into_response)
    } else if relay_request || mailbox_request {
        // Mailbox and relay owner checks also run on the blocking pool under
        // the request deadline, so a StateInner wait never blocks an async
        // worker. As for the policy namespace, the per-peer permit is taken
        // first and moves into the job: a check abandoned at the deadline
        // keeps its slot until it settles, so jobs cannot pile up past it.
        // A counter the replay window refused is answered first, with no job
        // and no slot: an earlier delivery may have committed, so a busy peer
        // must not turn that UNKNOWN into a capacity refusal. The replay and
        // capacity answers are part of admission, so their records name it.
        if let Some(phases) = &request_phases {
            phases.enter("admission");
        }
        let permit = if replay_refused {
            Err(federation_mailbox_unknown_outcome(
                StatusCode::SERVICE_UNAVAILABLE,
                "authenticated mailbox transport counter refused",
            )
            .into_response())
        } else {
            state.channel.bound.try_acquire().map_err(|error| {
                relay_failure_stage = MailboxRelayHomeRpcStage::RpcCapacity;
                error.into_response()
            })
        };
        match permit {
            Err(response) => Err(response),
            Ok(permit) => {
                let permit = Arc::new(permit);
                let job_permit = permit.clone();
                let checked = run_blocking_api(move || {
                    let _permit = job_permit;
                    authority()
                });
                match state
                    .channel
                    .control
                    .clock
                    .timeout_at(deadline, checked)
                    .await
                {
                    Ok(Ok(lease)) => Ok((lease, permit)),
                    Ok(Err(error)) => Err(error.into_response()),
                    Err(_) => {
                        if relay_request {
                            relay_failure_stage = MailboxRelayHomeRpcStage::HandlerDeadline;
                        }
                        label.expired(&state.channel.control);
                        Err(federation_mailbox_deadline_response(
                            relay_request,
                            mailbox_intent.as_ref(),
                        ))
                    }
                }
            }
        }
    } else {
        authority()
            .and_then(|lease| {
                state
                    .channel
                    .bound
                    .try_acquire()
                    .map(|permit| (lease, Arc::new(permit)))
            })
            .map_err(IntoResponse::into_response)
    };
    let response = match admitted {
        Err(response) => response,
        Ok((lease, permit)) => {
            parts.extensions.insert(FederationAuthenticatedPeer {
                lease: Some(lease.clone()),
                mailbox_permit: durable_request.then(|| permit.clone()),
                relay_phases: request_phases.clone().filter(|_| relay_request),
            });
            let request = axum::extract::Request::from_parts(parts, axum::body::Body::from(body));
            relay_failure_stage = MailboxRelayHomeRpcStage::HandlerResponse;
            if let Some(phases) = &request_phases {
                phases.enter("handler");
            }
            let mut policy_handler_expired = false;
            let mut mailbox_handler_expired = false;
            let response = match state
                .channel
                .control
                .clock
                .timeout_at(deadline, next.run(request))
                .await
            {
                Ok(response) => response,
                Err(_) if binding_request => federation_binding_unknown_outcome().into_response(),
                Err(_) if relay_request || mailbox_request => {
                    mailbox_handler_expired = true;
                    if relay_request {
                        relay_failure_stage = MailboxRelayHomeRpcStage::HandlerDeadline;
                    }
                    label.expired(&state.channel.control);
                    federation_mailbox_deadline_response(relay_request, mailbox_intent.as_ref())
                }
                Err(_) if prompt_policy_request => {
                    policy_handler_expired = true;
                    federation_prompt_policy_unknown_outcome().into_response()
                }
                Err(_) if outcome_request => ApiError::from_status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "remote wake outcome query handler deadline",
                )
                .into_response(),
                Err(_) if telemetry_request => ApiError::from_status(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "host utilization cache unavailable",
                )
                .into_response(),
                // A handler past its deadline is an UNKNOWN outcome for
                // this request only; it never tears down the link.
                Err(_) => return Ok(federation_request_timeout()),
            };
            if policy_handler_expired || mailbox_handler_expired {
                // Do not reacquire a contended owner after this deadline;
                // the admitted context authenticates only an unknown result,
                // and the expired request's phase stays the one it hit.
                response
            } else if prompt_policy_request {
                let check = state.ensure_current.clone();
                let lease = lease.clone();
                let permit = permit.clone();
                let checked = run_blocking_api(move || {
                    let _permit = permit;
                    check()?;
                    lease.with_incarnation(|| Ok(()))
                });
                match state
                    .channel
                    .control
                    .clock
                    .timeout_at(deadline, checked)
                    .await
                {
                    Ok(Ok(())) => response,
                    _ => federation_prompt_policy_unknown_outcome().into_response(),
                }
            } else if relay_request || mailbox_request {
                if let Some(phases) = &request_phases {
                    phases.enter("postAuthority");
                }
                let check = state.ensure_current.clone();
                let lease = lease.clone();
                let permit = permit.clone();
                let checked = run_blocking_api(move || {
                    let _permit = permit;
                    check()?;
                    lease.with_incarnation(|| Ok(()))
                });
                match state
                    .channel
                    .control
                    .clock
                    .timeout_at(deadline, checked)
                    .await
                {
                    Ok(Ok(())) => response,
                    Ok(Err(_)) if relay_request => {
                        relay_failure_stage = MailboxRelayHomeRpcStage::PostHandlerAuthority;
                        federation_mailbox_unknown_outcome(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "native mailbox relay authority changed",
                        )
                        .into_response()
                    }
                    Ok(Err(_)) => federation_mailbox_unknown_response(
                        mailbox_intent.as_ref(),
                        "authority_changed",
                    ),
                    Err(_) => {
                        if relay_request {
                            relay_failure_stage = MailboxRelayHomeRpcStage::HandlerDeadline;
                        }
                        label.expired(&state.channel.control);
                        federation_mailbox_deadline_response(relay_request, mailbox_intent.as_ref())
                    }
                }
            } else {
                // Relay and mailbox requests take the blocking branch above.
                match (state.ensure_current)().and_then(|_| lease.with_incarnation(|| Ok(()))) {
                    Ok(()) => response,
                    Err(_) if binding_request => {
                        federation_binding_unknown_outcome().into_response()
                    }
                    Err(error) => error.into_response(),
                }
            }
        }
    };
    // Normalize output failure before signing the exact final status and bytes.
    let response = if response_limit < MAX_ENCODED_OUTPUT_BYTES {
        // Smaller protocol limits retain their route-specific refusal and
        // unknown-outcome handling below; they already enforce the global cap.
        response
    } else {
        match state
            .channel
            .control
            .clock
            .timeout_at(
                deadline,
                bound_finite_http_response_with_limit(
                    response,
                    false,
                    response_limit.min(MAX_ENCODED_OUTPUT_BYTES),
                ),
            )
            .await
        {
            Ok(response) => response,
            Err(_) => {
                if relay_request || mailbox_request {
                    label.expired_in(&state.channel.control, "responseBody");
                }
                return Ok(federation_request_timeout());
            }
        }
    };
    let response = restore_output_failure(response);
    let (mut parts, body) = response.into_parts();
    let body = match state
        .channel
        .control
        .clock
        .timeout_at(deadline, axum::body::to_bytes(body, response_limit))
        .await
    {
        Ok(Ok(body)) => body,
        _ if telemetry_request => {
            // Oversized/unavailable telemetry is an authenticated read
            // refusal, not an unsigned reply that retires the healthy link.
            parts.status = StatusCode::SERVICE_UNAVAILABLE;
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            axum::body::Bytes::from_static(b"{\"error\":\"host utilization cache unavailable\"}")
        }
        Ok(Err(_)) => {
            // A response body that failed or overflowed while being
            // collected is not a security event. Answer a signed UNKNOWN
            // outcome, never an unsigned reply the sender must fence on.
            parts.status = StatusCode::SERVICE_UNAVAILABLE;
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            parts.headers.insert(
                axum::http::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            axum::body::Bytes::from_static(
                    b"{\"error\":\"federation response unavailable; the original operation outcome may be unknown\"}",
                )
        }
        Err(_) => {
            if relay_request || mailbox_request {
                label.expired_in(&state.channel.control, "responseBody");
            }
            return Ok(federation_request_timeout());
        }
    };
    if parts.status.is_server_error()
        && let Some(request) = relay_body.as_ref()
        && let Some(app) = state.channel.app.as_ref()
    {
        app.mailbox_store.relay_home_rpc_failures.note_with_phases(
            request,
            parts.status,
            relay_failure_stage,
            request_phases.as_deref(),
        );
    }
    // Encode the typed pre-write send refusal and the existing non-404
    // client diagnostics before signing. Other server failures stay unknown.
    let writer_admission = parts.status == StatusCode::SERVICE_UNAVAILABLE
        && parts
            .extensions
            .get::<MailboxRelayWriterAdmissionRefusal>()
            .is_some();
    let body = if let Some(request) = relay_body.as_ref()
        && (writer_admission
            || (parts.status.is_client_error() && parts.status != StatusCode::NOT_FOUND))
    {
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
        parts.headers.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        axum::body::Bytes::from(if writer_admission {
            mailbox_relay_writer_admission_body(request)
        } else {
            mailbox_relay_refusal_body(request, parts.status, &body)
        })
    } else {
        body
    };
    let response = federation_response_representation(
        &context,
        counter,
        direction,
        &representation,
        parts.status,
        &parts.headers,
        &body,
    )?;
    let tag = federation_mac(&context.keys[key + 1], &[&response])?;
    parts.headers.insert(
        FEDERATION_MAC_HEADER,
        federation_mac_header(&context, direction, counter, &tag)?,
    );
    Ok(Response::from_parts(parts, axum::body::Body::from(body)))
}

/// A mailbox or relay request that outlived its deadline: an authenticated
/// UNKNOWN outcome. Its work may still commit, so callers recover with the
/// unchanged original request.
fn federation_mailbox_deadline_response(
    relay_request: bool,
    mailbox_intent: Option<&FederationMailboxRequest>,
) -> Response {
    if relay_request {
        federation_mailbox_unknown_outcome(
            StatusCode::SERVICE_UNAVAILABLE,
            "native mailbox relay handler deadline",
        )
        .into_response()
    } else {
        federation_mailbox_unknown_response(mailbox_intent, "handler_deadline")
    }
}

fn federation_request_timeout() -> Response {
    (StatusCode::REQUEST_TIMEOUT, [("connection", "close")]).into_response()
}
