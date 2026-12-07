// The bridge's requests to the host: GET and POST as JSON, the response,
// transport and API error types, and the explicit safe-replay retry with
// the clauses that mark a rejection as replayable and its backoff. Does
// not own long-call allowances or decoding a response within a given
// wait (src/delegation_mcp_timeouts.rs). New file, split from
// delegation_mcp.rs.

use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::output_encoding::OutputLimitResponse;
use crate::runtime::session_stable_retry_delay;
#[cfg(test)]
use crate::runtime::session_stable_retry_jitter_percent;
use anyhow::Result;
use axum::http::StatusCode;
use serde_json::Value;
use std::time::Duration;

/// Clause shape of the typed storage-busy rejection the backend emits before
/// a write transaction begins or after a failed SQLite commit that remains
/// rollback-safe. A message carries the structural no-commit guarantee only
/// when one of its `;`-separated clauses, trimmed, BOTH starts with `no ` and
/// ends with the suffix below — i.e. "no mailbox write was committed by this
/// operation, so retry the same request" or the board-store analog. Matching
/// the negation structurally (not just the instruction tail) keeps a
/// hypothetical positive phrasing like "a mailbox write was committed by
/// this operation, so retry the same request" from ever being classified
/// retryable; a machine-readable error code is the eventual replacement.
const TERMAL_DELEGATION_NO_COMMIT_CLAUSE_PREFIX: &str = "no ";
const TERMAL_DELEGATION_NO_COMMIT_CLAUSE_SUFFIX: &str =
    " write was committed by this operation, so retry the same request";
/// Pure reads use a distinct exact clause: their pre-transaction rejection
/// attempted no mutation at all. Keep this machine-matched and fail-closed
/// alongside the structural no-commit write clause until typed error codes
/// replace both prose contracts.
const TERMAL_DELEGATION_SAFE_READ_RETRY_CLAUSE: &str =
    "no mutation was attempted by this read operation, so retry the same request";
/// Duplicate mailbox append requests can arrive while the original durable
/// row is waiting for its notification outcome to finalize. Replaying the
/// same idempotency-keyed request is safe even though the append itself
/// already committed, so this needs its own exact clause rather than the
/// structurally false no-commit wording.
pub(super) const TERMAL_DELEGATION_DURABLE_APPEND_RETRY_CLAUSE: &str =
    "the original mailbox append is durable and replaying the same idempotency key is safe";
/// Total attempts for an explicitly opted-in safe-replay rejection: one
/// initial try plus up to four replays. Base delays double from 200ms
/// (200/400/800/1600) and are
/// then dephased per session by deterministic jitter (see
/// `safe_replay_retry_jitter_percent`) so peers released by the same
/// saturation event do not re-collide in lockstep. The WHOLE helper honors a
/// single budget its caller supplies (one `request_timeout`, or a long call's
/// allowance such as `DelegationLongCall::MailboxSend`): each attempt's HTTP
/// timeout shrinks to the remaining budget, and no replay is attempted unless
/// the remaining budget can fund its delay plus
/// `TERMAL_DELEGATION_SAFE_REPLAY_MIN_REPLAY_BUDGET` of useful request time —
/// the caller then sees the last typed rejection rather than a
/// budget-starved transport error. A cumulative end-to-end deadline across a
/// whole multi-request operation remains future work.
const TERMAL_DELEGATION_SAFE_REPLAY_RETRY_ATTEMPTS: u32 = 5;
const TERMAL_DELEGATION_SAFE_REPLAY_RETRY_BASE_DELAY: Duration = Duration::from_millis(200);
const TERMAL_DELEGATION_SAFE_REPLAY_MIN_REPLAY_BUDGET: Duration = Duration::from_secs(2);

impl TermalDelegationMcpBridge {
    pub(crate) fn get_json(&self, path: &str) -> Result<Value> {
        self.decode_response(
            "GET",
            path,
            self.client
                .get(self.url(path))
                .timeout(self.request_timeout)
                .send(),
        )
    }

    pub(super) fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.decode_response(
            "POST",
            path,
            self.client
                .post(self.url(path))
                .timeout(self.request_timeout)
                .json(body)
                .send(),
        )
    }

    /// Explicit retry opt-in for operations whose callers have proved replay
    /// safe: pure reads, CAS acknowledgements/board writes, and
    /// idempotency-keyed mailbox appends. Generic bridge GET/POST helpers are
    /// deliberately single-attempt so future endpoints cannot inherit replay
    /// merely by returning matching prose.
    pub(crate) fn get_json_with_safe_replay(&self, path: &str) -> Result<Value> {
        self.request_json_with_safe_replay_retry("GET", path, self.request_timeout, |remaining| {
            self.client.get(self.url(path)).timeout(remaining).send()
        })
    }

    pub(super) fn post_json_with_safe_replay(&self, path: &str, body: &Value) -> Result<Value> {
        self.post_json_with_safe_replay_within(path, body, self.request_timeout)
    }

    /// Replays a request while the backend answers with a typed safe-replay
    /// storage-busy rejection (see the clause constants above for why replay
    /// is provably safe). The closure rebuilds the request from scratch on every
    /// attempt — with a per-attempt HTTP timeout shrunk to the remaining
    /// overall budget — so GET and POST share one bounded policy and the
    /// whole helper can never exceed its `budget` of wall time (one
    /// `request_timeout`, or a longer allowance such as
    /// `DelegationLongCall::MailboxSend`; apart from scheduler overhead, the jittered
    /// sleeps burn down the same deadline). Anything else — transport failures, other
    /// statuses, even other 503s — returns on the first attempt untouched:
    /// without a recognized write or read safety clause there is no
    /// structural guarantee that replay is safe, and blind replay would be
    /// wrong.
    pub(crate) fn request_json_with_safe_replay_retry(
        &self,
        method: &'static str,
        path: &str,
        budget: Duration,
        send: impl Fn(Duration) -> std::result::Result<reqwest::blocking::Response, reqwest::Error>,
    ) -> Result<Value> {
        let deadline = std::time::Instant::now() + budget;
        let mut completed_attempts = 0u32;
        loop {
            completed_attempts += 1;
            let remaining = deadline
                .saturating_duration_since(std::time::Instant::now())
                .max(Duration::from_millis(1));
            // A transport error names the whole budget, not what this attempt
            // had left of it.
            let result = self.decode_response_within(method, path, budget, send(remaining));
            let retry = completed_attempts < TERMAL_DELEGATION_SAFE_REPLAY_RETRY_ATTEMPTS
                && result
                    .as_ref()
                    .err()
                    .is_some_and(error_is_safe_replay_service_unavailable);
            if !retry {
                return result;
            }
            let delay = safe_replay_retry_delay(&self.serving_session_id, completed_attempts);
            // Only sleep-and-replay when the remaining budget can fund the
            // delay AND leave a minimally useful request window; otherwise
            // surface the last typed rejection now. The comparison is
            // one-sided on purpose: elapsed time can only turn a would-be
            // replay into an immediate return, never the reverse, which keeps
            // short-budget behavior deterministic under arbitrary scheduling
            // stalls.
            let budget_left = deadline.saturating_duration_since(std::time::Instant::now());
            if budget_left <= delay + TERMAL_DELEGATION_SAFE_REPLAY_MIN_REPLAY_BUDGET {
                return result;
            }
            (self.safe_replay_retry_sleeper)(delay);
        }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn decode_response(
        &self,
        method: &'static str,
        path: &str,
        response: std::result::Result<reqwest::blocking::Response, reqwest::Error>,
    ) -> Result<Value> {
        self.decode_response_within(method, path, self.request_timeout, response)
    }
}

#[derive(Debug)]
pub(crate) struct TermalDelegationResponseError {
    pub(crate) method: &'static str,
    pub(crate) path: String,
    pub(crate) message: String,
}

impl std::fmt::Display for TermalDelegationResponseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "TermAl delegation API {} {} returned an unusable successful response: {}",
            self.method, self.path, self.message
        )
    }
}

impl std::error::Error for TermalDelegationResponseError {}

#[derive(Debug)]
pub(crate) struct TermalDelegationTransportError {
    pub(crate) method: &'static str,
    pub(crate) path: String,
    pub(crate) phase: &'static str,
    pub(crate) timeout: Duration,
    pub(crate) source: reqwest::Error,
}

impl std::fmt::Display for TermalDelegationTransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let classification = if self.source.is_timeout() {
            format!("timed out after {:?}", self.timeout)
        } else if self.source.is_connect() {
            "could not connect".to_owned()
        } else {
            "transport failed".to_owned()
        };
        write!(
            formatter,
            "TermAl delegation API {} {} {} while {}: {}",
            self.method, self.path, classification, self.phase, self.source
        )
    }
}

impl std::error::Error for TermalDelegationTransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
pub(crate) struct TermalDelegationApiError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
    pub(crate) output_limit: Option<OutputLimitResponse>,
}

impl TermalDelegationApiError {
    pub(super) fn is_agent_command_not_found(&self) -> bool {
        self.status == StatusCode::NOT_FOUND && self.message == "agent command not found"
    }
}

/// True only for a typed safe-replay rejection whose body contains an exact
/// read/durable-append clause or a structural no-commit write clause. This
/// classifier is consulted only by explicit safe-replay call sites; generic
/// bridge requests remain single-attempt regardless of response prose.
pub(crate) fn error_is_safe_replay_service_unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<TermalDelegationApiError>()
        .is_some_and(|api_error| {
            api_error.status == StatusCode::SERVICE_UNAVAILABLE
                && message_carries_safe_replay_clause(&api_error.message)
        })
}

pub(crate) fn message_carries_safe_replay_clause(message: &str) -> bool {
    message.split(';').any(|clause| {
        let clause = clause.trim();
        clause == TERMAL_DELEGATION_SAFE_READ_RETRY_CLAUSE
            || clause == TERMAL_DELEGATION_DURABLE_APPEND_RETRY_CLAUSE
            || (clause.starts_with(TERMAL_DELEGATION_NO_COMMIT_CLAUSE_PREFIX)
                && clause.ends_with(TERMAL_DELEGATION_NO_COMMIT_CLAUSE_SUFFIX))
    })
}

/// Deterministic, session-stable jitter percentage in `75..=125`. Peers
/// released by the same saturation event dephase because their session ids
/// hash to different schedules, while any single bridge's schedule is exact
/// and test-assertable — no randomness, no clock reads (FNV-1a over the
/// session id and attempt number).
#[cfg(test)]
pub(super) fn safe_replay_retry_jitter_percent(session_id: &str, completed_attempts: u32) -> u32 {
    session_stable_retry_jitter_percent(session_id, completed_attempts)
}

/// Backoff after the Nth failed attempt: base 200ms doubling per failure
/// (200/400/800/1600 across the four replays permitted by
/// `TERMAL_DELEGATION_SAFE_REPLAY_RETRY_ATTEMPTS`), scaled by the session's
/// deterministic jitter percentage.
pub(super) fn safe_replay_retry_delay(session_id: &str, completed_attempts: u32) -> Duration {
    session_stable_retry_delay(
        TERMAL_DELEGATION_SAFE_REPLAY_RETRY_BASE_DELAY,
        session_id,
        completed_attempts,
    )
}

impl std::fmt::Display for TermalDelegationApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "TermAl delegation API returned {}: {}",
            self.status, self.message
        )
    }
}

impl std::error::Error for TermalDelegationApiError {}
