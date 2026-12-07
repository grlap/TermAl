// The request a frozen record is sent in and what comes back: the stages a
// verification is minted for, the check of Engram's receipt against the
// body, and the refusal the producer would give before a record is built.
// New file, split from engram_verification_record.rs.

use crate::engram_host::EngramHost;
use crate::engram_host_adapter::{EngramControlRequest, is_engram_record_id};
use crate::engram_verification_record::body::{
    EngramVerificationRecordBody, EngramVerificationRecordCheckOutcome,
    EngramVerificationRecordReceipt,
};
use crate::engram_verification_record::build::engram_verification_record_key;
use crate::engram_verification_record::progress::{
    EngramVerificationRecordFrozen, EngramVerificationRecordPending,
};
use crate::test_run_committed_input::{TestRunCommittedInput, TestRunCommittedInputOutcome};
use crate::test_run_registration::TestRunRegistration;
use crate::test_runs_disk::test_run_str;
use anyhow::Result;
use serde_json::Value;
use std::collections::HashSet;

/// The tokenless ordinary request sends the same frozen key and body bytes
/// on every attempt.
pub(crate) fn engram_verification_record_request(
    frozen: &EngramVerificationRecordFrozen,
) -> EngramControlRequest {
    EngramControlRequest::VerificationRecord {
        operation_key: engram_verification_record_key(&frozen.run_id),
        record: frozen.record.clone(),
    }
}

/// The stages the producer mints a verification for: those with a completion
/// time whose outcome is not `not_run`.
pub(crate) fn engram_verification_record_emitted_stages(
    body: &EngramVerificationRecordBody,
) -> Vec<&str> {
    body.checks
        .iter()
        .filter(|check| {
            check.completed_at.is_some()
                && check.outcome != EngramVerificationRecordCheckOutcome::NotRun
        })
        .map(|check| check.stage.as_str())
        .collect()
}

/// Whether `receipt` answers exactly `body`: its operation is the producer
/// object it names, a well-formed record id; one well-formed, distinct record
/// for each emitted stage (`engram_verification_record_emitted_stages`) and
/// no other; and the run's own outcome.
pub(crate) fn engram_verification_record_receipt_check(
    body: &EngramVerificationRecordBody,
    receipt: &EngramVerificationRecordReceipt,
) -> Result<(), &'static str> {
    if !is_engram_record_id(&receipt.producer) || receipt.operation != receipt.producer {
        return Err("the receipt does not name its producer as its operation");
    }
    if receipt.run_outcome != body.run.outcome {
        return Err("the receipt states another run outcome");
    }
    let emitted: HashSet<&str> = engram_verification_record_emitted_stages(body)
        .into_iter()
        .collect();
    if receipt.verifications.len() != emitted.len() {
        return Err("the receipt does not name one record per emitted check");
    }
    let mut stages = HashSet::new();
    let mut records = HashSet::new();
    for verification in &receipt.verifications {
        if !emitted.contains(verification.stage.as_str())
            || !stages.insert(verification.stage.as_str())
        {
            return Err("the receipt names a stage the producer does not record, or one twice");
        }
        if !is_engram_record_id(&verification.record_id)
            || !records.insert(verification.record_id.as_str())
        {
            return Err("the receipt names a malformed or repeated record id");
        }
    }
    Ok(())
}

/// Why the producer would refuse this run's record before it is built, as a
/// pending reason: a post-run checkout that is not clean, a root generation
/// outside a positive `i64`, or a stage start (or the run's end) before the
/// registration. Times are compared as recorded, never adjusted.
pub(crate) fn engram_verification_record_producer_refusal(
    registration: &TestRunRegistration,
    results: &Value,
) -> Option<EngramVerificationRecordPending> {
    if let Some(outcome) = TestRunCommittedInput::read(results)
        .and_then(|input| input.outcome)
        .filter(|outcome| *outcome != TestRunCommittedInputOutcome::Clean)
    {
        return Some(EngramVerificationRecordPending::PostRunNotClean { outcome });
    }
    if let Some(root) = registration.named_root.as_ref()
        && i64::try_from(root.generation).map_or(true, |generation| generation <= 0)
    {
        return Some(EngramVerificationRecordPending::RootGenerationOutOfRange {
            generation: root.generation,
        });
    }
    let time = |text: &str| EngramHost::check_timestamp(text);
    let registered = time(&registration.registered_at)?;
    if test_run_str(results, "ended")
        .and_then(|ended| time(&ended))
        .is_some_and(|ended| ended < registered)
    {
        return Some(EngramVerificationRecordPending::StartedBeforeRegistration { stage: None });
    }
    results
        .get("stages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|stage| {
            test_run_str(stage, "started")
                .and_then(|started| time(&started))
                .is_some_and(|started| started < registered)
        })
        .map(
            |stage| EngramVerificationRecordPending::StartedBeforeRegistration {
                stage: test_run_str(stage, "name"),
            },
        )
}
