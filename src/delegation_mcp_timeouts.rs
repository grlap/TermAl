// How long the delegation MCP bridge, and Codex above it, wait on the calls
// whose server work outlasts an ordinary request: one list of those calls
// (`DelegationLongCall`) with what each may spend, the allowance the bridge
// derives from it, the single-attempt POST that waits it out, the error for an
// outcome left unknown, the test injector of the turn-delivery budget, the
// span of a default delegation wait and the poll sleep that keeps it, and the
// `tool_timeout_sec` Codex is given for the whole delegation server. It also
// holds two request bodies every bridge call shares, because each must know
// the wait it was given: the response decoder (`decode_response_within`,
// which `decode_response` calls with the ordinary timeout) and the
// safe-replay POST within a budget (`post_json_with_safe_replay_within`).
// Does not own the server budgets these cover (`pinned_git_read.rs`,
// `engram_source_roots.rs`, `acceptance_evaluation_api.rs`,
// `engram_host_adapter.rs`, the Codex child lifecycle constants), the tools
// that make these calls (`delegation_mcp.rs`, `delegation_mcp_source_root.rs`),
// the bridge's ordinary request wrappers
// and its replay classification and backoff, or the Codex config the tool
// timeout is written into (`delegation_mcp.rs`). New module: the follow-up
// allowance, the response decoder and the safe-replay POST body moved here
// from `delegation_mcp.rs` (which is already past its size limit), each
// taking the wait it names; the rest is new, derived from the doubled
// load-sensitive limits.

use crate::acceptance_evaluation_api::{
    ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT, acceptance_evaluation_evidence_budget,
    acceptance_evaluation_request_overrun_budget, acceptance_evaluation_request_tracker_budget,
    acceptance_evaluation_submit_budget,
};
use crate::codex_delegation_release::{
    CODEX_CHILD_RELEASE_WAIT_TIMEOUT, CODEX_CHILD_RESULT_FENCE_TIMEOUT,
    CODEX_CHILD_UNARCHIVE_REPLY_TIMEOUT, CODEX_THREAD_RECONCILIATION_REPLY_TIMEOUT,
};
use crate::delegation_mcp::{
    TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS, TERMAL_DELEGATION_MCP_HTTP_TIMEOUT,
    TermalDelegationApiError, TermalDelegationMcpBridge, TermalDelegationResponseError,
    TermalDelegationTransportError,
};
use crate::delegation_mcp_durability_pending::durability_pending_for_request;
use crate::engram_host_adapter::ENGRAM_MIN_CALL_TIMEOUT;
use crate::engram_named_root_capacity::{
    ENGRAM_NAMED_ROOT_RELEASE_AUTHORITY_BUDGET, ENGRAM_NAMED_ROOT_RELEASE_FLIGHT_WAIT,
};
use crate::engram_named_root_release::{
    ENGRAM_NAMED_ROOT_RELEASE_HOLDER_VERIFY_BUDGET, ENGRAM_NAMED_ROOT_RELEASE_PERSIST_BUDGET,
};
use crate::engram_source_roots::ENGRAM_SOURCE_ROOT_NAMING_BUDGET;
use crate::federation_mailbox_rpc::FEDERATION_MAILBOX_UNKNOWN_OUTCOME;
use crate::output_encoding::output_limit_details;
use crate::pinned_git_read::SOURCE_READ_TIMEOUT;
use anyhow::Result;
use axum::http::StatusCode;
use serde_json::Value;
use std::time::Duration;

/// The serial recovery waits a follow-up may make before its admission.
pub(crate) fn termal_delegation_followup_recovery_allowance() -> Duration {
    CODEX_CHILD_RELEASE_WAIT_TIMEOUT
        + CODEX_THREAD_RECONCILIATION_REPLY_TIMEOUT * 2
        + CODEX_CHILD_RESULT_FENCE_TIMEOUT
        + CODEX_CHILD_UNARCHIVE_REPLY_TIMEOUT
}

/// What delivering a turn inline may spend: a spawn, a follow-up and a mailbox
/// send that wakes an idle target deliver a turn before they answer. The
/// allowance covers provider preparation and source observation.
pub(crate) fn termal_delegation_turn_delivery_budget() -> Duration {
    SOURCE_READ_TIMEOUT
}

/// Defines `DelegationLongCall` and its `ALL` from one list of variants, so
/// a call added to the enum is in `ALL`, and so in Codex's tool timeout, by
/// construction.
macro_rules! delegation_long_calls {
    ($($(#[$attribute:meta])* $variant:ident,)*) => {
        /// A delegation tool call whose server work outlasts an ordinary request.
        /// The one list the bridge's allowances and Codex's tool timeout both
        /// come from.
        #[derive(Clone, Copy, Debug)]
        pub(crate) enum DelegationLongCall {
            $($(#[$attribute])* $variant,)*
        }

        impl DelegationLongCall {
            pub(crate) const ALL: &'static [Self] = &[$(Self::$variant,)*];
        }
    };
}

delegation_long_calls! {
    /// Creates the child and delivers its first ordinary turn.
    Spawn,
    /// Reads the tracker within its budget, then spawns the evaluator.
    EvaluationRequest,
    /// May run the tracker twice, and waits for the writer before and after.
    EvaluationSubmit,
    /// All recovered pages/records share this attempt's existing IO quota.
    EvidenceRead,
    /// Bounded by the naming budget. An enqueued durability deadline remains
    /// pending: a name may still commit after the reply.
    SourceRootNaming,
    /// Waits out a running reclamation pass, then the release's authority
    /// budget and the writer's confirmation and acknowledgement.
    NamedRootRelease,
    /// Recovers the child's thread, then delivers its re-armed turn.
    Followup,
    /// Wakes an idle target and delivers its turn; its safe replays share the
    /// allowance.
    MailboxSend,
}

impl DelegationLongCall {
    /// What the call may spend beyond an ordinary request, where delivering a
    /// turn inline may spend `turn_delivery`.
    pub(crate) fn budget(self, turn_delivery: Duration) -> Duration {
        match self {
            Self::Spawn => turn_delivery,
            Self::EvaluationRequest => {
                acceptance_evaluation_request_tracker_budget()
                    + acceptance_evaluation_request_overrun_budget()
                    + turn_delivery
            }
            Self::EvaluationSubmit => acceptance_evaluation_submit_budget(),
            Self::EvidenceRead => {
                acceptance_evaluation_evidence_budget() + ACCEPTANCE_EVALUATION_PERSIST_ACK_TIMEOUT
            }
            // A call admitted just before a shared phase expires retains its
            // full minimum window. Keep the client alive for that overrun.
            Self::SourceRootNaming => ENGRAM_SOURCE_ROOT_NAMING_BUDGET + ENGRAM_MIN_CALL_TIMEOUT,
            Self::NamedRootRelease => {
                ENGRAM_NAMED_ROOT_RELEASE_FLIGHT_WAIT
                    + ENGRAM_NAMED_ROOT_RELEASE_HOLDER_VERIFY_BUDGET
                    + ENGRAM_NAMED_ROOT_RELEASE_AUTHORITY_BUDGET
                    + ENGRAM_NAMED_ROOT_RELEASE_PERSIST_BUDGET * 2
                    + ENGRAM_MIN_CALL_TIMEOUT
            }
            Self::Followup => termal_delegation_followup_recovery_allowance() + turn_delivery,
            Self::MailboxSend => turn_delivery,
        }
    }
}

/// How much longer than the bridge's own wait Codex waits on a TermAl
/// delegation tool call, so the bridge's answer, a timeout included, still
/// reaches it.
pub(crate) const TERMAL_DELEGATION_MCP_CODEX_TOOL_MARGIN: Duration = Duration::from_secs(5);

/// The longest a `termal_wait_delegations` call on one delegation with the
/// default wait may take: the wait, which never sleeps past its deadline,
/// then its last status read, which may start at the deadline, then the
/// result read when that read finds the delegation finished. Each further
/// delegation a wait names adds a status read and a result read.
pub(crate) fn termal_delegation_default_wait_span() -> Duration {
    Duration::from_millis(TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS)
        + TERMAL_DELEGATION_MCP_HTTP_TIMEOUT * 2
}

/// How long a `termal_wait_delegations` round sleeps before the next: its
/// poll interval, but never past the wait's deadline, so the wait's span is
/// its timeout plus the reads after it (`termal_delegation_default_wait_span`).
pub(crate) fn termal_delegation_wait_poll_sleep(
    poll_interval: Duration,
    deadline: std::time::Instant,
    now: std::time::Instant,
) -> Duration {
    poll_interval.min(deadline.saturating_duration_since(now))
}

/// How long Codex may wait on one call of a TermAl delegation tool, its
/// `tool_timeout_sec` (Codex's own default is 60 s): the longest allowance the
/// bridge gives any long call (`DelegationLongCall::ALL`), or the span of a
/// default wait on one delegation if longer, and a margin. So for a call the
/// bridge starts at once, Codex never ends it while the bridge and the server
/// are still deciding, a failure it reports never leaves a result the server
/// kept, and a default wait on one delegation gives its own answer,
/// `timedOut` or the result. Codex's clock runs from the call, though, and the
/// bridge serves one call at a time: a call queued behind another, or one the
/// bridge first reads the caller's classification or resolves a prompt for,
/// can be cut by Codex and still run, as can a longer wait or one naming more
/// delegations.
pub(crate) fn termal_delegation_mcp_codex_tool_timeout() -> Duration {
    let turn_delivery = termal_delegation_turn_delivery_budget();
    let longest_allowance = DelegationLongCall::ALL
        .iter()
        .map(|call| call.budget(turn_delivery) + TERMAL_DELEGATION_MCP_HTTP_TIMEOUT)
        .max()
        .expect("at least one long call");
    termal_delegation_codex_tool_timeout_for(
        longest_allowance,
        termal_delegation_default_wait_span(),
    )
}

/// Codex's tool timeout for the longest long-call allowance and the span of a
/// default wait: whichever is longer, and the margin.
pub(crate) fn termal_delegation_codex_tool_timeout_for(
    longest_allowance: Duration,
    wait_span: Duration,
) -> Duration {
    longest_allowance.max(wait_span) + TERMAL_DELEGATION_MCP_CODEX_TOOL_MARGIN
}

/// `termal_delegation_mcp_codex_tool_timeout` in whole seconds, rounded up, as
/// Codex's config and the wait tool's description state it.
pub(crate) fn termal_delegation_mcp_codex_tool_timeout_secs() -> u64 {
    termal_delegation_mcp_codex_tool_timeout()
        .as_secs_f64()
        .ceil() as u64
}

/// A call whose outcome is unknown after a transport or decoding failure:
/// `message` says what to do and embeds the failure, and the wait that ran
/// out, for a transport failure, is kept as data rather than as a source, so a
/// rendering of the whole chain (`{:#}`, as the coordination CLI prints)
/// shows the failure once.
#[derive(Debug)]
pub(crate) struct TermalDelegationUnknownOutcome {
    pub(crate) message: String,
    /// The wait that ran out, for a transport failure. Production shows only
    /// `message`, which embeds the failure; the tests read this to prove
    /// which wait a call was given.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) transport_timeout: Option<Duration>,
    /// The host's status, when the host's own error answer reported the
    /// mailbox outcome unknown (`host_reported_mailbox_unknown_outcome`).
    pub(crate) status: Option<StatusCode>,
}

impl std::fmt::Display for TermalDelegationUnknownOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TermalDelegationUnknownOutcome {}

/// Whether `err` leaves a call's outcome unknown: the request may have
/// reached the server (a transport failure), or the server answered success
/// with a body the bridge could not read. A refusal the server answered
/// (`TermalDelegationApiError`) is a known outcome unless the central mailbox
/// relay explicitly reports that its already-started operation is uncertain.
pub(crate) fn termal_delegation_outcome_is_unknown(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TermalDelegationTransportError>()
        .is_some()
        || err
            .downcast_ref::<TermalDelegationResponseError>()
            .is_some()
        || err
            .downcast_ref::<TermalDelegationApiError>()
            .is_some_and(host_reported_mailbox_unknown_outcome)
}

/// Whether the host's own error answer reports a mailbox operation's outcome
/// as unknown: a server error whose message carries the complete
/// unknown-outcome clause. Text the bridge or a caller wrote never counts.
pub(crate) fn host_reported_mailbox_unknown_outcome(error: &TermalDelegationApiError) -> bool {
    error.status.is_server_error()
        && error
            .message
            .split(';')
            .any(|clause| clause.trim() == FEDERATION_MAILBOX_UNKNOWN_OUTCOME)
}

/// `message`, which embeds `err`, as a `TermalDelegationUnknownOutcome`.
pub(crate) fn termal_delegation_unknown_outcome(
    err: &anyhow::Error,
    message: String,
) -> anyhow::Error {
    TermalDelegationUnknownOutcome {
        message,
        transport_timeout: err
            .downcast_ref::<TermalDelegationTransportError>()
            .map(|transport| transport.timeout),
        status: err
            .downcast_ref::<TermalDelegationApiError>()
            .filter(|error| host_reported_mailbox_unknown_outcome(error))
            .map(|error| error.status),
    }
    .into()
}

impl TermalDelegationMcpBridge {
    /// How long the bridge waits on `call`, its allowance: the call's budget,
    /// what it may spend beyond an ordinary request, plus the normal request
    /// timeout.
    pub(crate) fn allowance(&self, call: DelegationLongCall) -> Duration {
        call.budget(self.turn_delivery_budget) + self.request_timeout
    }

    /// A single-attempt POST for `call`, waited on for its allowance; a
    /// transport error names that wait.
    pub(crate) fn post_long_call(
        &self,
        call: DelegationLongCall,
        path: &str,
        body: &Value,
    ) -> Result<Value> {
        self.post_long_call_with_sender(call, path, body, |request| request.send())
    }

    // Keep request construction and response classification together while
    // allowing a scripted transport clock to check issued-stage overruns.
    pub(crate) fn post_long_call_with_sender(
        &self,
        call: DelegationLongCall,
        path: &str,
        body: &Value,
        send: impl FnOnce(
            reqwest::blocking::RequestBuilder,
        ) -> reqwest::Result<reqwest::blocking::Response>,
    ) -> Result<Value> {
        let allowance = self.allowance(call);
        self.decode_response_for_request_within(
            "POST",
            path,
            allowance,
            Some(body),
            send(
                self.client
                    .post(self.url(path))
                    .timeout(allowance)
                    .json(body),
            ),
        )
    }

    /// Test-only injection point for the turn-delivery budget, so a test that
    /// withholds a response waits its own request timeout, not a production
    /// wake budget.
    #[cfg(test)]
    pub(crate) fn with_turn_delivery_budget(mut self, budget: Duration) -> Self {
        self.turn_delivery_budget = budget;
        self
    }

    pub(crate) fn post_json_with_safe_replay_within(
        &self,
        path: &str,
        body: &Value,
        budget: Duration,
    ) -> Result<Value> {
        self.request_json_with_safe_replay_retry("POST", path, budget, |remaining| {
            self.client
                .post(self.url(path))
                .timeout(remaining)
                .json(body)
                .send()
        })
    }

    /// `decode_response` for a call sent with its own allowance, `timeout`, so
    /// a transport error names the wait that ran out rather than the ordinary
    /// request timeout.
    pub(crate) fn decode_response_within(
        &self,
        method: &'static str,
        path: &str,
        timeout: Duration,
        response: std::result::Result<reqwest::blocking::Response, reqwest::Error>,
    ) -> Result<Value> {
        self.decode_response_for_request_within(method, path, timeout, None, response)
    }

    /// Only the single-attempt long-call path supplies the original body.
    /// Generic requests cannot opt into an operation's pending contract.
    fn decode_response_for_request_within(
        &self,
        method: &'static str,
        path: &str,
        timeout: Duration,
        original_request: Option<&Value>,
        response: std::result::Result<reqwest::blocking::Response, reqwest::Error>,
    ) -> Result<Value> {
        let response = response.map_err(|source| TermalDelegationTransportError {
            method,
            path: path.to_owned(),
            phase: "sending request",
            timeout,
            source,
        })?;
        let status = response.status();
        let text = response
            .text()
            .map_err(|source| TermalDelegationTransportError {
                method,
                path: path.to_owned(),
                phase: "reading response body",
                timeout,
                source,
            })?;
        if status.is_success() {
            return serde_json::from_str(&text).map_err(|source| {
                TermalDelegationResponseError {
                    method,
                    path: path.to_owned(),
                    message: format!("failed to parse successful response JSON: {source}"),
                }
                .into()
            });
        }
        let parsed = serde_json::from_str::<Value>(&text).ok();
        if let (Some(request), Some(value)) = (original_request, parsed.as_ref())
            && let Some(pending) = durability_pending_for_request(
                status,
                method,
                path,
                &self.serving_session_id,
                request,
                value,
            )
        {
            return Err(pending.into());
        }
        let output_limit = parsed.as_ref().and_then(output_limit_details);
        let message = parsed
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or(text);
        Err(TermalDelegationApiError {
            status,
            message,
            output_limit,
        }
        .into())
    }
}
