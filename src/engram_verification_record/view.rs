// A run's record as the host itself holds it, for the test-run detail and
// the authoritative verification read: the view, the live-or-retained
// registration it is read from, and the binding-retry detail. New file,
// split from engram_verification_record.rs.

use crate::engram_verification_record::body::{
    EngramVerificationRecordReceipt, EngramVerificationRecordRunOutcome,
};
use crate::engram_verification_record::progress::{
    EngramVerificationBindingRefusal, TestRunVerificationAck,
};
use crate::state::StateInner;
use crate::test_run_registration::TestRunRegistration;
use crate::test_runs::TestRunSummary;
use crate::wire::ApiError;
use anyhow::Result;
use serde::Serialize;

/// A run's Engram verification record as the host itself holds it, for the
/// exact run read (`GET /api/test-runs/{id}`, `detail.verificationRecord`):
/// the host's own ack, whatever the state file beside the run says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunVerificationRecordView {
    /// `settled`, `received` (Engram answered; not yet settled here),
    /// `unassociated` (Engram answered; no launch observation can carry it,
    /// with the reason in `detail`), `pending` (retained binding retry),
    /// `rejected` (refused by Engram) or `refusedByHost` (before sending).
    pub(crate) state: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) record_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) run_outcome: Option<EngramVerificationRecordRunOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

/// `run_id`'s registration, live or else retained with its compacted history.
pub(crate) fn test_run_registration_live_or_retained<'a>(
    inner: &'a StateInner,
    run_id: &str,
) -> Option<&'a TestRunRegistration> {
    inner.test_run_registrations.get(run_id).or_else(|| {
        inner
            .test_run_compacted
            .get(run_id)
            .and_then(|row| row.registration.as_ref())
    })
}

fn test_run_verification_record_view(
    ack: &TestRunVerificationAck,
) -> TestRunVerificationRecordView {
    let receipt_view =
        |state, receipt: &EngramVerificationRecordReceipt| TestRunVerificationRecordView {
            state,
            record_ids: receipt
                .verifications
                .iter()
                .map(|record| record.record_id.clone())
                .collect(),
            run_outcome: Some(receipt.run_outcome),
            detail: None,
        };
    let refusal_view = |state, detail: &String| TestRunVerificationRecordView {
        state,
        record_ids: Vec::new(),
        run_outcome: None,
        detail: Some(detail.clone()),
    };
    match ack {
        TestRunVerificationAck::BindingRetry { wait, .. } => {
            refusal_view("pending", &verification_binding_retry_detail(*wait))
        }
        TestRunVerificationAck::Settled { receipt, .. } => receipt_view("settled", receipt),
        TestRunVerificationAck::Received { receipt, .. } => receipt_view("received", receipt),
        TestRunVerificationAck::Unassociated {
            receipt, reason, ..
        } => TestRunVerificationRecordView {
            detail: Some(reason.clone()),
            ..receipt_view("unassociated", receipt)
        },
        TestRunVerificationAck::Rejected { detail, .. } => refusal_view("rejected", detail),
        TestRunVerificationAck::LocalUnclassified { detail } => {
            refusal_view("refusedByHost", detail)
        }
    }
}

pub(crate) fn verification_binding_retry_detail(
    wait: Option<EngramVerificationBindingRefusal>,
) -> String {
    match wait {
        Some(field) => format!(
            "Engram deferred the record (field: {}). Waiting for the original holder and workspace",
            field.field()
        ),
        None => "replaying the original verification request after an uncertain reply".to_owned(),
    }
}

/// The host's own ack of `run`'s record, live or retained, for the exact
/// run's detail; none while nothing was received or refused.
/// `selected_request` is the request identity of the artifact the detail was
/// selected for: only that artifact's own registration lends it a record,
/// never a registration under a reused run id for another request.
pub(crate) fn test_run_verification_record_for_detail(
    inner: &StateInner,
    run: &TestRunSummary,
    selected_request: Option<&str>,
) -> Option<TestRunVerificationRecordView> {
    let registration = test_run_registration_live_or_retained(inner, &run.run_id)?;
    if selected_request != Some(registration.request_identity.as_str()) {
        return None;
    }
    registration
        .verification_record
        .as_ref()
        .map(test_run_verification_record_view)
}

/// The authoritative read of a run's record
/// (`GET /api/test-runs/{id}?view=verification`): the host's own ack from
/// the run's live or retained registration, with no read of the run's files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunVerificationRead {
    pub(crate) run_id: String,
    /// Null while the host holds no answer for the run.
    pub(crate) verification_record: Option<TestRunVerificationRecordView>,
}

pub(crate) fn test_run_verification_read(
    inner: &StateInner,
    run_id: &str,
) -> Result<TestRunVerificationRead, ApiError> {
    let registration = test_run_registration_live_or_retained(inner, run_id)
        .ok_or_else(|| ApiError::not_found("unknown test run"))?;
    Ok(TestRunVerificationRead {
        run_id: registration.run_id.clone(),
        verification_record: registration
            .verification_record
            .as_ref()
            .map(test_run_verification_record_view),
    })
}
