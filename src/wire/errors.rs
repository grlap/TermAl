// API errors: `ApiError` with its in-process classifier `ApiErrorKind`, the
// durability-deadline detail an operation boundary may attach, and the
// conversion to an HTTP response. Does not own any request or response
// payload. New file, split from wire.rs.

use crate::delegations::truncate_chars;
use crate::engram_store_transient::ENGRAM_STORE_TRANSIENT_API_CODE;
use crate::mailbox_relay_errors::NATIVE_MAILBOX_HOME_ASSOCIATION_MISSING_CODE;
use crate::mailbox_relay_routes::UNKNOWN_NATIVE_MAILBOX_LOCATOR_CODE;
use crate::output_encoding::{Json, OutputLimitResponse, ResponseMutationOutcome};
use crate::state_lock_observer::StateLockBlock;
use crate::wire::state::ErrorResponse;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};

/// In-process classifier metadata for `ApiError`.
///
/// Most kinds stay local. Typed boundaries, such as federation settings,
/// expose stable refusal codes beside `error`. Remote proxy
/// decoding reconstructs an `ApiError` from status plus `{ error }` (any such
/// code is lost), so any caller that needs typed recovery must attach the kind
/// locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApiErrorKind {
    OutputLimitExceeded {
        limit: usize,
        outcome: ResponseMutationOutcome,
    },
    FederationMailboxUpgradeRequired,
    FederationMailboxWriterAdmission,
    FederationMailboxDirectoryFence,
    /// Local cause metadata; never reconstructed from remote error text.
    FederationMailboxCentralDurability,
    FederationMailboxReadExpired,
    FederationMailboxReadConflict,
    /// The initial read selected no page because the mailbox was not visible.
    FederationMailboxReadNotFound,
    /// A public domain mailbox 404 after the original native route missed.
    NativeMailboxRouteMiss,
    /// An authorized native relay lookup found no matching resource for its caller.
    UnknownNativeMailboxLocator,
    NativeMailboxHomeAssociationMissing,
    /// Retirement is observed, not inferred from a missing row. Only the
    /// initial capture boundary can certify that no page was selected.
    MailboxParticipantRetiredDuringRead {
        before_page: bool,
    },
    #[cfg_attr(not(unix), allow(dead_code))]
    GitDocumentBecameSymlink,
    GitDocumentInvalidUtf8,
    GitDocumentNotFile,
    GitDocumentNotFound,
    GitDocumentTooLarge,
    /// A local session lookup or remote-session-target resolution missed.
    LocalSessionMissing,
    /// A known launch lacks durable identity needed to admit a run wait.
    TestRunWaitRegistrationUnavailable,
    RemoteConnectionUnavailable,
    /// An owned federation SSH child could not be proven reaped. Never start
    /// another process for that pair until explicit operator reconciliation.
    FederationSshCleanupUnknown,
    /// A fresh evaluator's first brief was not acknowledged as durable, so its
    /// delegation was retired before any turn and the request may be repeated.
    AcceptanceEvaluationFirstBriefUnacknowledged,
    /// An evaluation was requested before any turn opened in its newly named
    /// source root: the root takes effect at the naming session's next turn,
    /// whose opening Engram sights, so a later turn may request it again.
    AcceptanceEvaluationNamedRootTurnPending,
    /// The named root has no current source-identity sighting at the judged
    /// cut. A retained revision-only sighting does not satisfy this precondition.
    AcceptanceEvaluationNamedRootSightingUnavailable,
    /// Federation operator settings refusals. The settings route alone puts
    /// their stable code beside `error` (`federation_operator_code`).
    FederationExpectedVersionRequired,
    FederationVersionConflict,
    FederationCentralStale,
    FederationCentralMismatch,
    FederationInvalidBinding,
    FederationBoundSessions,
    /// Retained exact receipt forbids recreating an explicitly retired queue.
    FederationExecutorAssociationRetired,
    /// The project's Engram store refused because it is in repair
    /// (`engram_store_transient`). Its stable code goes beside `error`, so a
    /// caller can resend the unchanged request once the store is ready.
    EngramStoreTransient,
    /// Source-owner metadata was refused because the project has no Engram
    /// binaryPath configured. Its stable code goes beside `error`, so the
    /// launcher can name that remedy for this refusal alone.
    EngramSourceOwnerUnconfigured,
}

impl ApiErrorKind {
    /// The stable code the federation settings route reports for one of its
    /// typed refusals; None for every other kind.
    pub(crate) fn federation_operator_code(self) -> Option<&'static str> {
        Some(match self {
            Self::FederationExpectedVersionRequired => "federation_expected_version_required",
            Self::FederationVersionConflict => "federation_version_conflict",
            Self::FederationCentralStale => "federation_central_stale",
            Self::FederationCentralMismatch => "federation_central_mismatch",
            Self::FederationInvalidBinding => "federation_invalid_binding",
            Self::FederationBoundSessions => "federation_bound_sessions",
            _ => return None,
        })
    }
}

/// Only an operation boundary may expose an enqueued fence's deadline as
/// pending. Shared authority/startup helpers retain the fact without changing
/// their ordinary error responses.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DurabilityPendingOperation {
    TestRunRegistration,
    AcceptanceEvaluationSubmission,
    NamedRootNaming,
    NamedRootRelease,
}

#[derive(Debug)]
pub(crate) struct EnqueuedDurabilityDeadline {
    pub(crate) identity: Value,
    pub(crate) operation: Option<DurabilityPendingOperation>,
    pub(crate) state_lock: Option<StateLockBlock>,
}

#[derive(Debug)]
pub(crate) struct ApiError {
    pub(crate) message: String,
    pub(crate) status: StatusCode,
    // In-process classifier metadata. Only explicit typed boundaries expose
    // selected codes; remote proxy JSON decoding reconstructs `ApiError` with
    // `kind: None`; callers that need typed recovery must tag errors locally.
    pub(crate) kind: Option<ApiErrorKind>,
    pub(crate) durability_deadline: Option<EnqueuedDurabilityDeadline>,
}

impl ApiError {
    // Status-specific constructors — mirror the HTTP status codes they
    // wrap. Nothing interesting to document; the method name says it.
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: StatusCode::BAD_REQUEST,
            kind: None,
            durability_deadline: None,
        }
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: StatusCode::CONFLICT,
            kind: None,
            durability_deadline: None,
        }
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: StatusCode::NOT_FOUND,
            kind: None,
            durability_deadline: None,
        }
    }

    pub(crate) fn local_session_missing() -> Self {
        Self::not_found("session not found").with_kind(ApiErrorKind::LocalSessionMissing)
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: None,
            durability_deadline: None,
        }
    }

    pub(crate) fn bad_gateway(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: StatusCode::BAD_GATEWAY,
            kind: None,
            durability_deadline: None,
        }
    }

    /// A 503 for a refusal that `engram_store_transient` classified: nothing
    /// was done, and the unchanged request may succeed once the store is ready.
    pub(crate) fn engram_store_transient(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::SERVICE_UNAVAILABLE, message)
            .with_kind(ApiErrorKind::EngramStoreTransient)
    }

    /// Builds the value from status.
    pub(crate) fn from_status(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status,
            kind: None,
            durability_deadline: None,
        }
    }

    /// Tags error handling; selected kinds also have explicit wire contracts.
    pub(crate) fn with_kind(mut self, kind: ApiErrorKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// Call only for an exact Deadline after successfully sending its fence.
    /// Neither a failed send nor another fence error establishes this fact.
    pub(crate) fn enqueued_durability_deadline(
        message: impl Into<String>,
        identity: Value,
    ) -> Self {
        let mut error = Self::internal(message);
        error.durability_deadline = Some(EnqueuedDurabilityDeadline {
            identity,
            operation: None,
            state_lock: None,
        });
        error
    }

    pub(crate) fn is_enqueued_durability_deadline(&self) -> bool {
        self.durability_deadline.is_some()
    }

    pub(crate) fn at_durability_boundary(mut self, operation: DurabilityPendingOperation) -> Self {
        if let Some(deadline) = &mut self.durability_deadline {
            deadline.operation = Some(operation);
            self.status = StatusCode::SERVICE_UNAVAILABLE;
            self.message = format!(
                "{}; the operation may still commit; retry the unchanged original request",
                truncate_chars(&self.message, 800),
            );
        }
        self
    }
}

impl IntoResponse for ApiError {
    /// Converts the value into response.
    fn into_response(self) -> Response {
        if let Some(ApiErrorKind::OutputLimitExceeded { limit, outcome }) = self.kind {
            return OutputLimitResponse { limit, outcome }.response();
        }
        if matches!(self.kind, Some(ApiErrorKind::LocalSessionMissing)) {
            // Remote HTTP errors have no local kind, even when their status is
            // 404. Only absence from this server's lookup can emit this code.
            return (
                self.status,
                Json(json!({
                    "error": self.message,
                    "code": "local_session_missing",
                })),
            )
                .into_response();
        }
        if matches!(self.kind, Some(ApiErrorKind::EngramStoreTransient)) {
            return (
                self.status,
                Json(json!({
                    "error": self.message,
                    "code": ENGRAM_STORE_TRANSIENT_API_CODE,
                })),
            )
                .into_response();
        }
        if self.kind == Some(ApiErrorKind::EngramSourceOwnerUnconfigured) {
            return (
                self.status,
                Json(json!({
                    "error": self.message,
                    "code": "engram_source_owner_unconfigured",
                })),
            )
                .into_response();
        }
        if let Some(ApiErrorKind::MailboxParticipantRetiredDuringRead { before_page }) = self.kind {
            return (
                self.status,
                Json(json!({
                    "error": self.message,
                    "code": "participant_retired_during_read",
                    "effect": if before_page { "notEntered" } else { "unknown" },
                })),
            )
                .into_response();
        }
        if self.kind == Some(ApiErrorKind::NativeMailboxRouteMiss) {
            return (
                self.status,
                Json(json!({ "error": self.message, "code": "native_mailbox_route_miss" })),
            )
                .into_response();
        }
        let relay_code = match self.kind {
            Some(ApiErrorKind::UnknownNativeMailboxLocator) => {
                Some(UNKNOWN_NATIVE_MAILBOX_LOCATOR_CODE)
            }
            Some(ApiErrorKind::NativeMailboxHomeAssociationMissing) => {
                Some(NATIVE_MAILBOX_HOME_ASSOCIATION_MISSING_CODE)
            }
            _ => None,
        };
        if let Some(code) = relay_code {
            return (
                self.status,
                Json(json!({ "error": self.message, "code": code })),
            )
                .into_response();
        }
        if let Some(deadline) = self.durability_deadline
            && let Some(operation) = deadline.operation
        {
            let mut body = json!({
                "error": truncate_chars(&self.message, 2048),
                "contract": "termal-durability-pending",
                "version": 1,
                "code": "durability_pending",
                "outcome": "pending",
                "operation": operation,
                "identity": deadline.identity,
                "retry": { "mode": "same_request" },
            });
            if matches!(operation, DurabilityPendingOperation::TestRunRegistration)
                && let Some(block) = deadline.state_lock
            {
                body["stateLock"] = serde_json::to_value(block).unwrap_or(Value::Null);
            }
            return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
        }
        let body = Json(ErrorResponse {
            error: self.message,
        });
        (self.status, body).into_response()
    }
}
