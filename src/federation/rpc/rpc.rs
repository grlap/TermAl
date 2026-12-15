// Owns bounded machine-to-machine federation HTTP, not routing or mailbox state.
// New async transport, separate from src/remote/; it never forwards through a browser.

use crate::federation::entrypoints::FederationBindingCommand;
use crate::federation::executor::{
    FederationExecutorOutcomeRequest, FederationExecutorWakeRequest,
};
use crate::federation::link::{
    FEDERATION_PROTOCOL_VERSION, FederationChannel, FederationLinkLease, federation_stale_link,
};
use crate::federation::mailbox::{FederationMailboxRequest, FederationParticipationCommand};
use crate::federation::onboarding::FederationOnboardingRpc;
use crate::federation::prompt::FederationPromptPolicyRequest;
use crate::federation::rpc::listener::FederationAuthorityCheck;
use crate::federation::rpc::native_binding_proof::FederationNativeBindingRequest;
use crate::federation::rpc::protocol::FederationHealth;
use crate::mailbox_relay::MailboxRelayRequest;
use crate::remote::RemoteForwardPortLease;
use crate::wire::ApiError;
use anyhow::Result;
use axum::http::StatusCode;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct FederationRpcClient {
    pub(crate) client: reqwest::Client,
    pub(crate) address: SocketAddr,
    pub(crate) channel: FederationChannel,
    pub(crate) ensure_current: FederationAuthorityCheck,
    /// Keeps the allocated local forward port reserved in the process-wide
    /// SSH forward-port pool until every RPC client clone and dialer drops.
    pub(crate) _forward_port_lease: Option<Arc<RemoteForwardPortLease>>,
    #[cfg(test)]
    pub(crate) allocation_blocked: Arc<dyn Fn(u64) + Send + Sync>,
    /// Called once a signed request is ready, just before the last caller
    /// deadline check and its dispatch.
    #[cfg(test)]
    pub(crate) before_dispatch: Arc<dyn Fn() + Send + Sync>,
}

pub(crate) enum FederationRpcRoute {
    Health(FederationLinkLease),
    HostUtilization(FederationLinkLease),
    Onboarding(FederationLinkLease, FederationOnboardingRpc),
    Mailbox(FederationLinkLease, FederationMailboxRequest),
    NativeBinding(FederationLinkLease, FederationNativeBindingRequest),
    #[cfg_attr(not(test), allow(dead_code))] // Unmounted policy foundation.
    PromptPolicy(FederationLinkLease, FederationPromptPolicyRequest),
    ExecutorWake(FederationLinkLease, FederationExecutorWakeRequest),
    ExecutorOutcome(FederationLinkLease, FederationExecutorOutcomeRequest),
    Binding(FederationLinkLease, FederationBindingCommand),
    Participation(FederationLinkLease, FederationParticipationCommand),
    MailboxRelay(FederationLinkLease, MailboxRelayRequest),
}

impl FederationRpcClient {
    pub(crate) fn new(
        port: u16,
        channel: FederationChannel,
        ensure_current: FederationAuthorityCheck,
    ) -> Result<Self, ApiError> {
        if port == 0 {
            return Err(ApiError::bad_request("invalid federation forward port"));
        }
        let builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .no_gzip();
        #[cfg(test)]
        let builder = if channel.control.clock.io_deadlines {
            // The fixture's channel clock owns the same request budget; an
            // independent reqwest wall timer must not race its controlled time.
            builder
        } else {
            builder.timeout(Duration::from_secs(10))
        };
        #[cfg(not(test))]
        let builder = builder.timeout(Duration::from_secs(10));
        let client = builder
            .build()
            .map_err(|_| ApiError::internal("failed to initialize federation HTTP client"))?;
        Ok(Self {
            client,
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            channel,
            ensure_current,
            _forward_port_lease: None,
            #[cfg(test)]
            allocation_blocked: Arc::new(|_| {}),
            #[cfg(test)]
            before_dispatch: Arc::new(|| {}),
        })
    }

    pub(crate) fn with_forward_port_lease(
        mut self,
        lease: Option<Arc<RemoteForwardPortLease>>,
    ) -> Self {
        self._forward_port_lease = lease;
        self
    }

    #[cfg(test)]
    pub(crate) async fn open_link(&self) -> Result<FederationLinkLease, ApiError> {
        let context = self.channel.security_context()?;
        self.channel.security_current(&context)?;
        self.channel.current_lease()
    }
    pub(crate) async fn health(&self, lease: &FederationLinkLease) -> Result<(), ApiError> {
        // Onboarding reports are diagnostic; their probes do not own the
        // lifetime of this already authenticated connection.
        self.authenticated_health(lease).await
    }

    pub(crate) async fn authenticated_health(
        &self,
        lease: &FederationLinkLease,
    ) -> Result<(), ApiError> {
        let response = self
            .request(FederationRpcRoute::Health(lease.clone()))
            .await?;
        self.validate_health(lease, response)
    }

    pub(crate) fn retain_health_refusal(
        &self,
        lease: &FederationLinkLease,
        error: &ApiError,
    ) -> bool {
        if lease.with_incarnation(|| Ok(())).is_err() {
            // MAC, verify, authority and incarnation failures, and unsigned or
            // over-limit replies, already fenced this context in the
            // authenticated RPC owner; never revive that connection. A
            // timeout or transport failure leaves the lease current and is
            // kept below as a diagnostic.
            return false;
        }
        if let Err(authority) = self.channel.current_authority_checked(false) {
            if !matches!(
                authority.status,
                StatusCode::LOCKED | StatusCode::TOO_MANY_REQUESTS
            ) {
                self.channel.invalidate_if_current(lease);
                return false;
            }
        }
        // A signed application refusal (including 409) is diagnostic while
        // the actual pair authority is current. Its status is not a new fence.
        let _ = error;
        self.channel
            .observe_attestation_failure(None, "health", "diagnosticUnavailable", false);
        true
    }

    pub(crate) fn validate_health(
        &self,
        lease: &FederationLinkLease,
        health: FederationHealth,
    ) -> Result<(), ApiError> {
        let outcome = lease.with_incarnation(|| {
            if health.protocol_version != FEDERATION_PROTOCOL_VERSION
                || health.host_id != self.channel.snapshot.peer.host_id
                || health.host_generation != self.channel.snapshot.peer.host_generation
                || health.enrollment_generation != self.channel.snapshot.enrollment_generation
                || health.link_incarnation != lease.incarnation
            {
                return Err(federation_stale_link());
            }
            Ok(())
        });
        if outcome.is_err() {
            self.channel.invalidate_if_current(lease);
        }
        outcome
    }
}

pub(crate) fn federation_transport_unavailable() -> ApiError {
    ApiError::from_status(
        StatusCode::SERVICE_UNAVAILABLE,
        "federation peer unavailable; original operation outcome may be unknown",
    )
}
