// What this host holds about one record on its way: why it is pending, its
// progress beside the run, the acknowledgment kept on the registration,
// the frozen body with its digest, what a look, a send step and a
// settlement came to, and the link and route of the initiating session's
// connection. New file, split from engram_verification_record.rs.

use crate::engram_capabilities::EngramVerificationRecordSupport;
use crate::engram_host_adapter::{EngramConnectionConfig, EngramHostAdapter, sha256_hex};
use crate::engram_source_id::EngramSourceIdDifference;
use crate::engram_verification_record::body::{
    EngramVerificationRecordBody, EngramVerificationRecordReceipt,
};
use crate::engram_verification_record::build::engram_verification_record_text;
use crate::test_run_committed_input::TestRunCommittedInputOutcome;
use crate::test_run_observations::TestRunCommandObservation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Why a frozen record has not been sent, or not settled.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum EngramVerificationRecordPending {
    /// The initiating session's ordinary work-session answer does not list
    /// the capability under the current connection and child generation.
    CapabilityUnsupported {
        support: EngramVerificationRecordSupport,
    },
    /// The initiating session no longer exists. No other session's
    /// connection is ever used in its place.
    InitiatingSessionGone,
    /// The initiating session's project has no enabled Engram connection.
    NoConnection,
    /// Historical progress only; current routing does not emit this reason.
    AwaitingNamingBinding,
    /// A stage is neither a test, build nor admitted lint check. Preparation
    /// names it without building a body; the tick rejects a completed generic
    /// run locally. Declared-native runs await their original end as Waiting,
    /// before classification; their exclusion from local rejection is defensive.
    UnclassifiedStages { stages: Vec<String> },
    /// The run's checkout was not clean after it. The producer admits only a
    /// clean post-run input today, so nothing is sent.
    PostRunNotClean {
        outcome: TestRunCommittedInputOutcome,
    },
    /// The registration's root generation is not a positive `i64`.
    RootGenerationOutOfRange { generation: u64 },
    /// A stage's recorded start precedes the registration, or the run ended
    /// before it: the producer refuses such a record, and no timestamp is
    /// ever adjusted to pass.
    StartedBeforeRegistration { stage: Option<String> },
    /// Engram answered with an error that is not a definite refusal of the
    /// record (`code`: transient, such as `deadline_exceeded` or `busy`, or
    /// unknown to this host); the same frozen body is sent again under the
    /// same key.
    RemoteDeferred { code: String },
    /// The producer explicitly refused this body without recording it.
    BindingDeferred {
        field: EngramVerificationBindingRefusal,
    },
    /// The project's authority store is no longer the registration's.
    StoreChanged,
    /// The frozen body beside the run cannot be read back exactly; it is
    /// never rebuilt, so the record stays unsent.
    BodyUnreadable,
    /// The frozen body beside the run is not the record the host builds now
    /// from its own registration and the run's request and results: written
    /// before the host froze it, changed since, or the run's files changed.
    /// It is never sent, nor settled from.
    BodyMismatch,
    /// The receipt held beside the run does not answer the frozen body
    /// (`engram_verification_record_receipt_check`): it is not settled from,
    /// and the same body goes again under the same key.
    ReceiptMismatch { detail: String },
    /// The frozen body is not the body the held receipt answered (its digest
    /// differs from the one kept with the receipt), though it is the host's
    /// record of the run's files as they now stand: those files and the body
    /// were rewritten after Engram's answer. Nothing is settled from it.
    AcknowledgedBodyChanged,
    /// The frozen body could not be written beside the run.
    PersistFailed,
    /// The committed-input run's record could not be built from its own
    /// registration, request and results (`detail` says why); nothing is
    /// frozen or sent.
    BodyNotBuilt { detail: String },
    /// Full owner observations differ; the artifact verdict is unchanged.
    SourceChanged {
        detail: String,
        changes: Vec<EngramSourceIdDifference>,
    },
    /// The call failed without an answer from Engram; it is sent again.
    TransportFailed { error_kind: String },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramVerificationBindingRefusal {
    ClaimLive,
    RootBound,
}

impl EngramVerificationBindingRefusal {
    pub(crate) fn field(self) -> &'static str {
        match self {
            Self::ClaimLive => "claim_live",
            Self::RootBound => "root_bound",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum EngramVerificationRecordProgress {
    Pending {
        reason: EngramVerificationRecordPending,
    },
    /// Engram answered with a valid receipt: never sent again. Its records
    /// have not yet reached the run's own launch observation durably (the
    /// row's artifact may attach only after the launcher exits); a later look
    /// settles them from this receipt alone.
    Received {
        receipt: EngramVerificationRecordReceipt,
    },
    Settled {
        receipt: EngramVerificationRecordReceipt,
    },
    /// Engram received the records, but no launch observation of the run can
    /// carry them any longer (`reason`): final, with no host check credit.
    Unassociated {
        receipt: EngramVerificationRecordReceipt,
        reason: String,
    },
    /// Engram refused the record or answered unreadably: not sent again.
    Rejected { detail: String },
}

/// What the host itself observed of a run's record, kept on its registration
/// (`TestRunRegistration::verification_record`) under the state lock: the
/// authority for whether the record is held, finished, or acknowledged. The
/// run directory's state file, which an agent can write, only mirrors it.
/// A receipt is bound to the body it answered by `body_digest`
/// (`engram_verification_record_body_digest`): a frozen body that no longer
/// has that digest is acknowledged by nothing, however it was rewritten.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum TestRunVerificationAck {
    /// A typed, definitive refusal kept with the digest of the original body.
    /// Once `wait` is cleared durably, its resend may have reached Engram.
    /// Recover an uncertain delivery by exact replay without rechecking readiness.
    BindingRetry {
        wait: Option<EngramVerificationBindingRefusal>,
        body_digest: String,
    },
    /// Engram's receipt as the host received and checked it; not settled yet.
    Received {
        receipt: EngramVerificationRecordReceipt,
        #[serde(default)]
        body_digest: String,
    },
    /// That receipt's records reached the run's launch observation durably.
    Settled {
        receipt: EngramVerificationRecordReceipt,
        #[serde(default)]
        body_digest: String,
    },
    /// Engram received the record, but local settlement ended for `reason`.
    /// Either the run directory is gone or no launch observation of a
    /// terminal run can carry its records. This outcome grants no host check
    /// credit and the producer stops looking at the run.
    Unassociated {
        receipt: EngramVerificationRecordReceipt,
        #[serde(default)]
        body_digest: String,
        reason: String,
    },
    /// The host saw Engram refuse the record, answer it unreadably, or locally
    /// retired an unsent legacy input.
    Rejected {
        detail: String,
        /// Kept only for a definitive producer reply, from the body sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        producer_body_digest: Option<String>,
    },
    /// Final local refusal before any producer send. Its presentation can be
    /// repaired after restart without reopening delivery or granting credit.
    LocalUnclassified { detail: String },
}

impl TestRunVerificationAck {
    /// The digest of the body a received or settled receipt answered.
    pub(crate) fn body_digest(&self) -> Option<&str> {
        match self {
            Self::Received { body_digest, .. }
            | Self::Settled { body_digest, .. }
            | Self::Unassociated { body_digest, .. } => Some(body_digest),
            Self::BindingRetry { .. } | Self::Rejected { .. } | Self::LocalUnclassified { .. } => {
                None
            }
        }
    }

    pub(crate) fn frozen_body_digest(&self) -> Option<&str> {
        match self {
            Self::BindingRetry { body_digest, .. } => Some(body_digest),
            _ => self.body_digest(),
        }
    }
}

/// The SHA-256 of `body`'s canonical text (`engram_verification_record_text`,
/// the frozen bytes the host writes and sends); empty when it does not
/// serialize, which no acknowledgment ever matches.
pub(crate) fn engram_verification_record_body_digest(
    body: &EngramVerificationRecordBody,
) -> String {
    engram_verification_record_text(body)
        .map(|text| sha256_hex(text.as_bytes()))
        .unwrap_or_default()
}

/// Whether `digest`, kept on an acknowledgment, is the digest of `body`.
pub(crate) fn engram_verification_record_digest_answers(
    digest: &str,
    body: &EngramVerificationRecordBody,
) -> bool {
    !digest.is_empty() && engram_verification_record_body_digest(body) == digest
}

/// One run's frozen record, ready to send.
#[derive(Clone)]
pub(crate) struct EngramVerificationRecordFrozen {
    pub(crate) run_dir: PathBuf,
    pub(crate) run_id: String,
    /// The persisted body; it re-serializes to the exact persisted text.
    pub(crate) record: Value,
    pub(crate) body: EngramVerificationRecordBody,
}

impl std::fmt::Debug for EngramVerificationRecordFrozen {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EngramVerificationRecordFrozen")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

/// What one look at a registered run found before any call to Engram.
#[derive(Clone, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum EngramVerificationRecordPrepared {
    /// The run is not a bound, registered committed-input run: it emits
    /// nothing.
    NotEligible,
    /// Its results are not terminal yet.
    Waiting,
    /// Settled or rejected before.
    Finished,
    /// Held pending without a call, as its state file now says.
    Pending(EngramVerificationRecordPending),
    Ready(EngramVerificationRecordFrozen),
    /// Answered with a valid receipt that is not settled yet: settled from
    /// the receipt alone, never sent again.
    ReceiptHeld {
        frozen: EngramVerificationRecordFrozen,
        receipt: EngramVerificationRecordReceipt,
    },
    /// The held receipt is retained locally and the producer stops retrying.
    MissingRunDirectory {
        receipt: EngramVerificationRecordReceipt,
        body_digest: String,
    },
}

/// What one send step did; beside the run, its state file says the same. A
/// valid receipt is recorded as received, not settled: it is settled only
/// once its records reached the run's own launch observation and that write
/// is read back durable (`AppState::complete_engram_verification_record`).
/// Until then every later look settles from the held receipt, with no
/// further send.
#[derive(Clone, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum EngramVerificationRecordStep {
    Pending(EngramVerificationRecordPending),
    BindingDeferred {
        field: EngramVerificationBindingRefusal,
        body_digest: String,
    },
    Rejected(String),
    ProducerRejected {
        detail: String,
        body_digest: String,
    },
    Received {
        body: EngramVerificationRecordBody,
        receipt: EngramVerificationRecordReceipt,
    },
}

/// What one settlement of a held receipt came to. Only `Settled` marks the
/// record settled; the others leave it received, for a later look.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum EngramVerificationRecordSettlement {
    Settled,
    /// No launch observation of this run carries its artifact yet (it
    /// attaches once the launcher exits), or the records did not all reach
    /// one.
    NoLaunchRow,
    /// The associations were written but not read back durable (`detail`).
    NotDurable {
        detail: String,
    },
    /// The receipt does not answer the body (`detail`): nothing is settled.
    ReceiptMismatch {
        detail: String,
    },
    /// The host already holds a receipt for another body of this run (its
    /// kept digest differs): nothing is settled for this one.
    AcknowledgedBodyChanged,
    /// No launch observation of the terminal run can carry its records any
    /// longer (`reason`): the receipt is final as unassociated.
    Unassociated {
        reason: String,
    },
}

/// What associating a receipt's records found: the run's own launch rows as
/// they now stand, each carrying every record, or none that does.
pub(crate) enum EngramVerificationRecordAssociation {
    Associated(Vec<TestRunCommandObservation>),
    NoLaunchRow,
}

/// The initiating session's ordinary work-session connection. The owning
/// session is audit only.
pub(crate) struct EngramVerificationRecordLink<'a> {
    pub(crate) adapter: &'a EngramHostAdapter,
    pub(crate) connection: &'a EngramConnectionConfig,
    pub(crate) timeout: Duration,
}

/// An owned `EngramVerificationRecordLink`, carried off the state lock: the
/// initiating session's owner-managed ordinary connection.
pub(crate) struct EngramVerificationRecordRoute {
    pub(crate) adapter: Arc<EngramHostAdapter>,
    pub(crate) connection: EngramConnectionConfig,
    pub(crate) timeout: Duration,
}

impl EngramVerificationRecordRoute {
    pub(crate) fn link(&self) -> EngramVerificationRecordLink<'_> {
        EngramVerificationRecordLink {
            adapter: &self.adapter,
            connection: &self.connection,
            timeout: self.timeout,
        }
    }
}
