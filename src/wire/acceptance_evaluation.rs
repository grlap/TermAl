// The acceptance evaluation a delegation carries: its mode, the evaluation
// with its submission state, receipt extract and blocking verdict, and the
// persisted form it is read back from. Does not own what an evaluation
// does (src/acceptance/). New file, split from wire.rs.

use crate::acceptance::{
    AcceptanceCriterionBinding, AcceptanceEvaluationAttemptHistory, AcceptanceSelectedEvidence,
    AcceptanceSourcePayload, acceptance_evaluation_receipt_extract,
    deserialize_acceptance_optional_source_id,
};
use crate::engram_host_adapter::EngramAuthorityStoreKey;
use crate::engram_named_root_binding::EngramWorkNamingToken;
use crate::engram_source_id::EngramSourceId;
use crate::engram_source_roots::{AcceptanceEvaluationSourceClaim, AcceptanceEvaluationSourceRoot};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Who may judge a task's acceptance criteria, in Engram's own words.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AcceptanceEvaluationMode {
    SameSession,
    SubAgent,
    IndependentSession,
}

/// What an evaluator delegation judges. The bases are the revisions the host
/// read before spawning; the evaluator submits against exactly those, so a
/// task that moved on is refused by the tracker instead of silently covered.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(
    rename_all = "camelCase",
    try_from = "PersistedDelegationAcceptanceEvaluation"
)]
pub(crate) struct DelegationAcceptanceEvaluation {
    pub(crate) work_ref: String,
    pub(crate) mode: AcceptanceEvaluationMode,
    /// Host-attested at child creation, never supplied by the evaluator.
    /// Legacy sub-agent targets without this pair cannot submit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) execution_identity: Option<String>,
    pub(crate) acceptance_basis: i64,
    pub(crate) evidence_basis: i64,
    pub(crate) criteria_count: usize,
    /// The criteria bound to a typed host check when the brief was read: the
    /// submission refuses a pass on one that Engram could not admit. Empty on a
    /// record persisted before it was kept, which then submits as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) bindings: Vec<AcceptanceCriterionBinding>,
    /// The carried failing evaluation this one acknowledges: a failing
    /// evaluation whose criteria were revised on the run since. The
    /// submission names it to the tracker as `--supersedes`. Absent when none
    /// was carried, and on a record persisted before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) supersedes: Option<String>,
    /// One key per spawn (the delegation id): the tracker replays an identical
    /// resend and refuses different content once one is recorded.
    pub(crate) attempt_key: String,
    /// The tracker store the brief was read from; the bases mean nothing in
    /// another one. Absent only on a record persisted before it was kept,
    /// which can no longer submit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) store: Option<EngramAuthorityStoreKey>,
    /// Historical declared source revision, kept without conversion. Fresh
    /// commands do not emit the retired fingerprint flag. An open historical
    /// write is retained in terminal attempt history instead of resent, with
    /// its earlier tracker outcome explicitly unresolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_fingerprint: Option<String>,
    /// Complete owner identity, private to the persisted host attempt.
    /// Historical attempts keep source_fingerprint without conversion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_id: Option<EngramSourceId>,
    /// The work's named source root the evaluation was requested on, when
    /// its claim had one (`engram_source_roots.rs`): the evaluator runs there
    /// and its fingerprint is taken there. The first submission is refused
    /// when the work's root has changed since. Absent when the evaluation
    /// measured the requesting session's workdir. Like `source_claim`, it is
    /// host bookkeeping that the stored record needs; the same serialization
    /// carries it to the UI, which does not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_root: Option<AcceptanceEvaluationSourceRoot>,
    /// The claim the requesting session was bound to when no root was named
    /// (`engram_source_roots.rs`): the first submission is refused if a root
    /// is named for it on this work since, whatever that session is bound to
    /// by then. Absent with a root, or with no binding at the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_claim: Option<AcceptanceEvaluationSourceClaim>,
    /// Immutable request fence, independent of current selection and receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) naming_history: Option<EngramWorkNamingToken>,
    #[serde(
        default,
        skip_serializing_if = "AcceptanceEvaluationSubmission::is_none"
    )]
    pub(crate) submission: AcceptanceEvaluationSubmission,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) attempt_history: Option<AcceptanceEvaluationAttemptHistory>,
    /// Host-private requester discovery selections for automatic refresh.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) selected_evidence: Vec<AcceptanceSelectedEvidence>,
}

/// What the host knows about this evaluator's one tracker write. `pending` is
/// persisted before the tracker runs, so a crash or a lost response never
/// reads as "nothing was recorded".
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum AcceptanceEvaluationSubmission {
    /// No active host write. Terminal history may still hold an unknown legacy
    /// write retired locally; this state alone proves no tracker outcome.
    #[default]
    None,
    /// `payload_digest` names the arguments and any saved source object.
    /// A shared source's temporary file location is outside that identity.
    Pending {
        payload_digest: String,
        started_at: String,
        #[serde(flatten)]
        original: AcceptanceEvaluationOpenWrite,
    },
    Recorded {
        receipt: AcceptanceEvaluationReceiptExtract,
        recorded_at: String,
    },
    Unconfirmed {
        payload_digest: String,
        reason: String,
        at: String,
        #[serde(flatten)]
        original: AcceptanceEvaluationOpenWrite,
    },
}

/// What an open write was sent as, kept so that its resend is the original
/// whatever the host's settings have become since (a renamed developer,
/// another model): the host's part of the command may drift, the write it must
/// replay may not. Retired legacy writes stay in terminal history instead.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcceptanceEvaluationOpenWrite {
    /// Canonical source object, saved before invocation and hidden from clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_payload: Option<AcceptanceSourcePayload>,
    /// Names the evaluator's own part of the command, its normalized verdicts:
    /// what "the same verdicts" is decided on.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) verdicts_digest: String,
    /// The exact argument list, within the command-line guard. Host-private:
    /// it names the actor and is persisted only, never served.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) args: Vec<String>,
}

impl AcceptanceEvaluationSubmission {
    pub(crate) fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    #[cfg(test)]
    pub(crate) fn open_write(&self) -> Option<&AcceptanceEvaluationOpenWrite> {
        match self {
            Self::Pending { original, .. } | Self::Unconfirmed { original, .. } => Some(original),
            Self::None | Self::Recorded { .. } => None,
        }
    }
}

impl DelegationAcceptanceEvaluation {
    /// What a client may see: everything but the host-private argument list.
    pub(crate) fn client_view(&self) -> Self {
        let mut view = self.clone();
        view.source_id = None;
        view.selected_evidence.clear();
        if let AcceptanceEvaluationSubmission::Pending { original, .. }
        | AcceptanceEvaluationSubmission::Unconfirmed { original, .. } = &mut view.submission
        {
            original.args.clear();
            original.source_payload = None;
        }
        if let Some(history) = view.attempt_history.as_mut() {
            history.expose_unavailable_refused_submissions(self);
            if let Some(refusal) = history.refusal.as_mut() {
                refusal.original.args.clear();
                refusal.original.source_payload = None;
            }
            for previous in &mut history.previous {
                previous.source_id = None;
                if let Some(refusal) = previous.refusal.as_mut() {
                    refusal.original.args.clear();
                    refusal.original.source_payload = None;
                }
                if let AcceptanceEvaluationSubmission::Pending { original, .. }
                | AcceptanceEvaluationSubmission::Unconfirmed { original, .. } =
                    &mut previous.submission
                {
                    original.args.clear();
                    original.source_payload = None;
                }
            }
        }
        view
    }
}

/// The bounded part of the tracker's receipt a parent needs. The raw receipt
/// (up to a whole control frame) goes to the evaluator once and is not kept.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcceptanceEvaluationReceiptExtract {
    // Older persisted host snapshots used evaluationHash. Always emit the ID
    // name; this alias is not the live producer's temporary hash fallback.
    #[serde(
        default,
        alias = "evaluationHash",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) evaluation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) passed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verdicts_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) blocking: Option<AcceptanceEvaluationBlockingVerdict>,
    #[serde(default)]
    pub(crate) replayed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) work_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) evaluated_cut: Option<i64>,
}

/// The first criterion that keeps the task from completing.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcceptanceEvaluationBlockingVerdict {
    pub(crate) position: u64,
    pub(crate) verdict: String,
}

/// The persisted shape, which still accepts the raw `outcome.receipt` the
/// first build stored and folds it into the bounded extract.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedDelegationAcceptanceEvaluation {
    pub(crate) work_ref: String,
    pub(crate) mode: AcceptanceEvaluationMode,
    #[serde(default)]
    pub(crate) parent_session: Option<String>,
    #[serde(default)]
    pub(crate) execution_identity: Option<String>,
    pub(crate) acceptance_basis: i64,
    pub(crate) evidence_basis: i64,
    pub(crate) criteria_count: usize,
    #[serde(default)]
    pub(crate) bindings: Vec<AcceptanceCriterionBinding>,
    #[serde(default)]
    pub(crate) supersedes: Option<String>,
    pub(crate) attempt_key: String,
    #[serde(default)]
    pub(crate) store: Option<EngramAuthorityStoreKey>,
    #[serde(default)]
    pub(crate) source_fingerprint: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_acceptance_optional_source_id"
    )]
    pub(crate) source_id: Option<EngramSourceId>,
    #[serde(default)]
    pub(crate) source_root: Option<AcceptanceEvaluationSourceRoot>,
    #[serde(default)]
    pub(crate) source_claim: Option<AcceptanceEvaluationSourceClaim>,
    #[serde(default)]
    pub(crate) naming_history: Option<EngramWorkNamingToken>,
    #[serde(default)]
    pub(crate) submission: AcceptanceEvaluationSubmission,
    #[serde(default)]
    pub(crate) attempt_history: Option<AcceptanceEvaluationAttemptHistory>,
    #[serde(default)]
    pub(crate) selected_evidence: Vec<AcceptanceSelectedEvidence>,
    #[serde(default)]
    pub(crate) outcome: Option<PersistedRawAcceptanceEvaluationOutcome>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedRawAcceptanceEvaluationOutcome {
    pub(crate) receipt: Value,
    pub(crate) recorded_at: String,
}

impl TryFrom<PersistedDelegationAcceptanceEvaluation> for DelegationAcceptanceEvaluation {
    type Error = &'static str;

    fn try_from(
        persisted: PersistedDelegationAcceptanceEvaluation,
    ) -> std::result::Result<Self, Self::Error> {
        if persisted.source_id.is_some() && persisted.source_fingerprint.is_some() {
            return Err("evaluation target has more than one source identity");
        }
        let submission = match (persisted.submission, persisted.outcome) {
            (AcceptanceEvaluationSubmission::None, Some(outcome)) => {
                AcceptanceEvaluationSubmission::Recorded {
                    receipt: acceptance_evaluation_receipt_extract(&outcome.receipt),
                    recorded_at: outcome.recorded_at,
                }
            }
            (submission, _) => submission,
        };
        Ok(Self {
            work_ref: persisted.work_ref,
            mode: persisted.mode,
            parent_session: persisted.parent_session,
            execution_identity: persisted.execution_identity,
            acceptance_basis: persisted.acceptance_basis,
            evidence_basis: persisted.evidence_basis,
            criteria_count: persisted.criteria_count,
            bindings: persisted.bindings,
            supersedes: persisted.supersedes,
            attempt_key: persisted.attempt_key,
            store: persisted.store,
            source_fingerprint: persisted.source_fingerprint,
            source_id: persisted.source_id,
            source_root: persisted.source_root,
            source_claim: persisted.source_claim,
            naming_history: persisted.naming_history,
            submission,
            attempt_history: persisted.attempt_history,
            selected_evidence: persisted.selected_evidence,
        })
    }
}
