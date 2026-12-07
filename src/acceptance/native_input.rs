// Native acceptance input is authenticated by the original host reservation
// and terminal. Reuse the producer's validation instead of interpreting its
// source_id results as launcher commit results. This consumer keeps acceptance's
// clean-source policy; the producer may still record unchanged local changes.

use crate::acceptance::committed_input::{
    AcceptanceCommittedInputRefusal, AcceptanceCommittedInputRunStart,
    AcceptanceRegisteredInputOutcome, acceptance_committed_input_read_results,
    acceptance_committed_input_run_outcome, acceptance_committed_input_run_start,
};
use crate::engram_source_id::EngramSourceId;
use crate::engram_verification_record::{
    EngramVerificationRecordRunOutcome, engram_verification_record_body,
    engram_verification_record_results_are_terminal,
};
use crate::test_run_registration::TestRunRegistration;
use crate::test_runs_disk::{TestRunJson, test_run_read_json};
use anyhow::Result;
use serde_json::Value;
use std::path::Path as FsPath;

pub(crate) fn acceptance_native_local_changes(
    registration: &TestRunRegistration,
) -> Option<AcceptanceCommittedInputRefusal> {
    let source = &registration.declared_native.as_ref()?.source.source_id;
    (!source.is_clean()).then(|| AcceptanceCommittedInputRefusal::NativeLocalChanges {
        run_id: registration.run_id.clone(),
    })
}

pub(crate) fn acceptance_registered_input_start(
    registration: &TestRunRegistration,
) -> AcceptanceCommittedInputRunStart {
    use AcceptanceCommittedInputRunStart as Start;
    if registration.declared_native.is_none() {
        return acceptance_committed_input_run_start(
            &registration.run_id,
            &registration.run_directory,
        );
    }
    let TestRunJson::Parsed(results, _, _) =
        acceptance_committed_input_read_results(&registration.run_directory)
    else {
        return Start::Unknown;
    };
    if engram_verification_record_results_are_terminal(registration, &results) {
        return Start::Started;
    }
    // The native host writes a running stage before publishing registration.
    // No terminal authority exists yet; disk alone cannot turn it into PASS.
    if registration.declared_terminal.is_none()
        && results.get("runId").and_then(Value::as_str) == Some(&registration.run_id)
        && results.get("state").and_then(Value::as_str) == Some("running")
        && results.get("ended").is_none_or(Value::is_null)
    {
        Start::Pending
    } else {
        Start::Unknown
    }
}

pub(crate) fn acceptance_registered_input_outcome(
    registration: &TestRunRegistration,
    current: &EngramSourceId,
) -> Result<AcceptanceRegisteredInputOutcome, AcceptanceCommittedInputRefusal> {
    use AcceptanceCommittedInputRefusal as Refusal;
    use AcceptanceRegisteredInputOutcome as Outcome;
    let Some(start) = &registration.declared_native else {
        return acceptance_committed_input_run_outcome(
            &registration.run_id,
            &registration.run_directory,
            current,
        );
    };
    let directory = FsPath::new(&registration.run_directory);
    let (TestRunJson::Parsed(request, _, _), TestRunJson::Parsed(results, _, _)) = (
        test_run_read_json(&directory.join("request.json")),
        acceptance_committed_input_read_results(&registration.run_directory),
    ) else {
        return Err(Refusal::ScanIncomplete);
    };
    if registration.declared_terminal.is_none()
        && results.get("runId").and_then(Value::as_str) == Some(&registration.run_id)
        && results.get("state").and_then(Value::as_str) == Some("running")
    {
        return Ok(Outcome::Pending);
    }
    // Rebuilding checks the immutable request identity, before/after owner,
    // complete source equality, exact terminal digest and native eligibility.
    // An incoherent newer run never permits selection of an older PASS.
    let body = engram_verification_record_body(registration, &request, &results)
        .map_err(|_| Refusal::ScanIncomplete)?;
    if start.source.source_id.commit != current.commit {
        return Ok(Outcome::NotApplicable);
    }
    if let Some(refusal) = acceptance_native_local_changes(registration) {
        return Err(refusal);
    }
    Ok(Outcome::Terminal(
        body.run.outcome == EngramVerificationRecordRunOutcome::Passed
            && start.source.source_id == *current,
    ))
}
