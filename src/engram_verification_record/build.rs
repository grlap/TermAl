// Building the record body once from a run's own files: the idempotency
// key, mode and run command, one check per stage of terminal results, the
// native body, the frame bound and envelope, and the body's canonical text
// and its exact read-back. Does not own the body types (body.rs) or stage
// classification (classify.rs). New file, split from
// engram_verification_record.rs.

use crate::acceptance::engram_control_request_frame_limit;
use crate::api::file_content_hash;
use crate::declared_run_observer::{DeclaredRunReservation, declared_run_result_state};
use crate::engram_check_recognition::EngramCommandExit;
use crate::engram_declared_tests::{EngramDeclaredBinding, engram_declared_words};
use crate::engram_host::EngramHost;
use crate::engram_host_adapter::EngramControlRequest;
use crate::engram_launcher_stages::engram_launcher_test_stages;
use crate::engram_source_id::{engram_source_id_change_detail, engram_source_id_differences};
use crate::engram_trx_artifact::{
    EngramTrxVerdict, engram_declared_artifact_result, engram_declared_refs,
    engram_declared_summary,
};
use crate::engram_turn_checks::{
    ENGRAM_CHECK_REF_MAX_BYTES, ENGRAM_CHECK_SUMMARY_MAX_BYTES, EngramVerificationKind,
};
use crate::engram_verification_record::body::{
    EngramVerificationRecordBody, EngramVerificationRecordCheck, EngramVerificationRecordCheckKind,
    EngramVerificationRecordCheckOutcome, EngramVerificationRecordCommitPostRun,
    EngramVerificationRecordInput, EngramVerificationRecordMode, EngramVerificationRecordPostRun,
    EngramVerificationRecordRegistration, EngramVerificationRecordRoot,
    EngramVerificationRecordRootState, EngramVerificationRecordRun,
    EngramVerificationRecordRunOutcome, EngramVerificationRecordSourcePostRun,
};
use crate::engram_verification_record::classify::{
    engram_verification_record_check_command, engram_verification_record_classify_stage,
    engram_verification_record_command_text, engram_verification_record_counts,
    engram_verification_record_planned_argv, engram_verification_record_stage_argv,
};
use crate::engram_verification_record::progress::{
    TestRunVerificationAck, engram_verification_record_digest_answers,
};
use crate::test_run_committed_input::{TestRunCommittedInput, TestRunCommittedInputOutcome};
use crate::test_run_named_root::test_run_request_is_committed_input;
use crate::test_run_registration::{TestRunRegistration, test_run_registration_identity};
use crate::test_runs::TestRunStageState;
use crate::test_runs_disk::{
    test_run_argv, test_run_results_are_terminal, test_run_source_endpoints, test_run_source_id,
    test_run_stage_state, test_run_str,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// The idempotency key of one run's record: one key per host run, so every
/// retry, before or after a restart, names the same record.
pub(crate) fn engram_verification_record_key(run_id: &str) -> String {
    format!("termal-run:{run_id}")
}

pub(super) fn engram_verification_record_mode(request: &Value) -> EngramVerificationRecordMode {
    if request.get("full").and_then(Value::as_bool) == Some(true) {
        EngramVerificationRecordMode::Full
    } else if request
        .get("liveEngram")
        .is_some_and(|live| !live.is_null())
    {
        EngramVerificationRecordMode::Live
    } else {
        EngramVerificationRecordMode::Focused
    }
}

/// The launcher's own recorded command (`command`, an argv, in results.json
/// or else request.json), when either records one. Today's launcher records
/// none, so `engram_verification_record_run_command` reconstructs it.
fn engram_verification_record_recorded_command(
    request: &Value,
    results: &Value,
) -> Option<Vec<String>> {
    if let Some(command) = request
        .get("nativeExecution")
        .and_then(Value::as_str)
        .and_then(|_| test_run_argv(request.get("observedCommand")))
        .filter(|argv| !argv.is_empty())
    {
        return Some(command);
    }
    [results, request]
        .into_iter()
        .find_map(|record| test_run_argv(record.get("command")).filter(|argv| !argv.is_empty()))
}

/// The launcher invocation reconstructed from a run's mode and input; a
/// focused run adds its planned command after `--`. Used only when the
/// launcher recorded no command of its own.
fn engram_verification_record_run_command(
    mode: EngramVerificationRecordMode,
    request: &Value,
) -> Vec<String> {
    let mut command: Vec<String> = [
        "node",
        "scripts/test-launcher.mjs",
        mode.word(),
        "--input",
        "commit",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if mode == EngramVerificationRecordMode::Focused
        && let Some(argv) = request
            .get("stages")
            .and_then(Value::as_array)
            .and_then(|stages| stages.first())
            .and_then(|stage| {
                let mut argv = vec![test_run_str(stage, "command")?];
                argv.extend(test_run_argv(stage.get("args")).unwrap_or_default());
                Some(argv)
            })
    {
        command.push("--".to_owned());
        command.extend(argv);
    }
    command
}

/// One stage of terminal results as a check; a stage that is neither a test,
/// build nor admitted lint check (`engram_verification_record_check_kind`)
/// fails the build of the whole record rather than leaving it out.
fn engram_verification_record_check(
    stage: &Value,
    planned: &HashMap<String, Vec<String>>,
    mode: EngramVerificationRecordMode,
    test_stages: &[String],
    admit_full_lint: bool,
) -> Result<EngramVerificationRecordCheck, EngramVerificationRecordBuildError> {
    let (name, argv, kind) = engram_verification_record_classify_stage(
        stage,
        planned,
        mode,
        test_stages,
        admit_full_lint,
    )?;
    let outcome = match test_run_stage_state(stage.get("state").and_then(Value::as_str)) {
        TestRunStageState::Passed => EngramVerificationRecordCheckOutcome::Passed,
        TestRunStageState::Failed => EngramVerificationRecordCheckOutcome::Failed,
        TestRunStageState::Unrun => EngramVerificationRecordCheckOutcome::NotRun,
        TestRunStageState::Running => EngramVerificationRecordCheckOutcome::Indeterminate,
    };
    let Some(kind) = kind else {
        return Err(
            format!("stage {name} is neither a test, build nor admitted lint check").into(),
        );
    };
    let command = engram_verification_record_command_text(&argv);
    let exit = stage.get("code").and_then(Value::as_i64);
    let mut refs = Vec::new();
    let command_ref = format!("command:{command}");
    if command_ref.len() <= ENGRAM_CHECK_REF_MAX_BYTES {
        refs.push(command_ref);
    }
    if let Some(code) = exit {
        refs.push(format!("exit:{code}"));
    }
    let outcome_word = match outcome {
        EngramVerificationRecordCheckOutcome::Passed => "passed",
        EngramVerificationRecordCheckOutcome::Failed => "failed",
        EngramVerificationRecordCheckOutcome::NotRun => "not run",
        EngramVerificationRecordCheckOutcome::Indeterminate => "interrupted",
    };
    let summary = match exit {
        Some(code) => format!("{name}: {outcome_word} (exit {code})"),
        None => format!("{name}: {outcome_word}"),
    };
    let check = EngramVerificationRecordCheck {
        stage: name,
        check_kind: kind,
        check_fingerprint: EngramHost::normalized_check_fingerprint(&command),
        command,
        started_at: test_run_str(stage, "started"),
        completed_at: test_run_str(stage, "ended"),
        outcome,
        summary: Some(summary),
        refs,
        counts: engram_verification_record_counts(stage),
    };
    Ok(check)
}

pub(crate) fn engram_verification_record_declared_check(
    stage: &Value,
    planned: &HashMap<String, Vec<String>>,
    binding: &EngramDeclaredBinding,
    exit: EngramCommandExit,
) -> Result<EngramVerificationRecordCheck, String> {
    let (name, argv) = engram_verification_record_stage_argv(stage, planned)?;
    if engram_declared_words(&binding.entry.command).ok().as_ref() != Some(&argv) {
        return Err("declared stage differs from the host's captured command".to_owned());
    }
    let command = engram_verification_record_check_command(&argv, EngramVerificationKind::Test)
        .ok_or("declared stage has no native command")?;
    if command.normalized.len() > 8192 {
        return Err("declared native command exceeds the verification contract".to_owned());
    }
    let result = engram_declared_artifact_result(binding);
    let outcome = match &result.verdict {
        EngramTrxVerdict::Pass => EngramVerificationRecordCheckOutcome::Passed,
        EngramTrxVerdict::Fail(_) => EngramVerificationRecordCheckOutcome::Failed,
        EngramTrxVerdict::Unknown(_) => EngramVerificationRecordCheckOutcome::Indeterminate,
    };
    let refs = engram_declared_refs(&command, Some(binding), exit, &result);
    let safe = |text: &str| {
        text == text.trim() && !text.chars().any(|c| {
        c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
    };
    let summary = engram_declared_summary(&command, Some(binding), exit, &result);
    if !safe(&command.normalized)
        || summary.len() > ENGRAM_CHECK_SUMMARY_MAX_BYTES
        || !safe(&summary)
        || refs.len() > 64
        || refs
            .iter()
            .any(|value| value.len() > ENGRAM_CHECK_REF_MAX_BYTES || !safe(value))
    {
        return Err("declared provenance is outside the verification text contract".to_owned());
    }
    let counts = result.counters.as_ref().map(|counters| {
        counters
            .values
            .iter()
            .cloned()
            .collect::<BTreeMap<String, u64>>()
    });
    if counts.as_ref().is_some_and(|counts| {
        counts.len() > 32 || counts.keys().any(|key| key.len() > 128 || !safe(key))
    }) {
        return Err("declared counters exceed the verification contract".to_owned());
    }
    Ok(EngramVerificationRecordCheck {
        stage: name,
        check_kind: EngramVerificationRecordCheckKind::Test,
        command: command.normalized.clone(),
        check_fingerprint: EngramHost::check_fingerprint(&command),
        started_at: test_run_str(stage, "started"),
        completed_at: test_run_str(stage, "ended"),
        outcome,
        summary: Some(summary),
        refs,
        counts,
    })
}

// Producer-only terminal admission. Generic launcher disk parsing is unchanged.
pub(crate) fn engram_verification_record_results_are_terminal(
    registration: &TestRunRegistration,
    results: &Value,
) -> bool {
    let Some(start) = &registration.declared_native else {
        return test_run_results_are_terminal(results);
    };
    let Some(terminal) = &registration.declared_terminal else {
        return false;
    };
    // A native artifact verdict may be unknown or failed despite exit 0 or
    // Claude ReportedSuccess. Only this host-owned terminal and exact digest
    // admit it; generic launchers keep their existing numeric terminal rule.
    let state = declared_run_result_state(&terminal.check);
    let exit = results.get("exitCode");
    if registration.registered_at != start.registered_at
        || registration.request_identity != start.request_identity
        || !start.accepts_registration_binding(registration.work_binding.as_ref())
        || registration.named_root.as_ref() != Some(&start.named)
        || registration.authority_store.as_ref() != Some(&start.store)
        || results.get("runId").and_then(Value::as_str) != Some(start.run_id.as_str())
        || results.get("state").and_then(Value::as_str) != Some(state)
        || !results
            .get("ended")
            .and_then(Value::as_str)
            .is_some_and(|ended| EngramHost::check_timestamp(ended).is_some())
    {
        return false;
    }
    let Some(stages) = results.get("stages").and_then(Value::as_array) else {
        return false;
    };
    let [stage] = stages.as_slice() else {
        return false;
    };
    stage.get("name").and_then(Value::as_str) == Some("focused")
        && stage.get("state").and_then(Value::as_str) == Some(state)
        && stage.get("reportedSuccess").and_then(Value::as_bool) == Some(terminal.reported_success)
        && stage.get("code") == exit
        && test_run_str(stage, "ended") == terminal.check.completed_at
        && serde_json::to_vec_pretty(results)
            .ok()
            .is_some_and(|bytes| file_content_hash(&bytes) == terminal.results_digest)
}

#[derive(Debug)]
pub(crate) enum EngramVerificationRecordBuildError {
    Invalid(String),
}

impl From<String> for EngramVerificationRecordBuildError {
    fn from(detail: String) -> Self {
        Self::Invalid(detail)
    }
}

impl From<&str> for EngramVerificationRecordBuildError {
    fn from(detail: &str) -> Self {
        Self::Invalid(detail.to_owned())
    }
}

/// The record of a bound committed-input run, from its registration and its
/// own request and terminal results; why not, when the run cannot emit one.
pub(crate) fn engram_verification_record_body(
    registration: &TestRunRegistration,
    request: &Value,
    results: &Value,
) -> Result<EngramVerificationRecordBody, String> {
    engram_verification_record_build_body(registration, request, results, None)
}

pub(crate) fn engram_verification_record_build_body(
    registration: &TestRunRegistration,
    request: &Value,
    results: &Value,
    retained_input: Option<&EngramVerificationRecordInput>,
) -> Result<EngramVerificationRecordBody, String> {
    engram_verification_record_try_build_body(registration, request, results, retained_input)
        .map_err(|error| match error {
            EngramVerificationRecordBuildError::Invalid(detail) => detail,
        })
}

// A retained body is checked in its original format, never converted during
// replay. Only that historical reader can reconstruct a commit projection
// from source-bearing artifacts; a fresh record keeps the complete identity.
pub(super) fn engram_verification_record_try_build_body(
    registration: &TestRunRegistration,
    request: &Value,
    results: &Value,
    retained_input: Option<&EngramVerificationRecordInput>,
) -> Result<EngramVerificationRecordBody, EngramVerificationRecordBuildError> {
    let body = engram_verification_record_build_with_stage_policy(
        registration,
        request,
        results,
        retained_input,
        true,
    );
    let Some(digest) = registration
        .verification_record
        .as_ref()
        .and_then(TestRunVerificationAck::body_digest)
        .filter(|digest| !digest.is_empty())
    else {
        return body;
    };
    if retained_input.is_none()
        || engram_verification_record_mode(request) != EngramVerificationRecordMode::Full
        || body
            .as_ref()
            .is_ok_and(|body| engram_verification_record_digest_answers(digest, body))
    {
        return body;
    }
    // The run directory is writable by the launcher. An old body can use the
    // old classification only when reconstruction matches the digest already
    // recorded by the host for an acknowledged receipt.
    let historical = engram_verification_record_build_with_stage_policy(
        registration,
        request,
        results,
        retained_input,
        false,
    );
    if historical
        .as_ref()
        .is_ok_and(|body| engram_verification_record_digest_answers(digest, body))
    {
        historical
    } else {
        body
    }
}

pub(crate) fn engram_verification_record_build_with_stage_policy(
    registration: &TestRunRegistration,
    request: &Value,
    results: &Value,
    retained_input: Option<&EngramVerificationRecordInput>,
    admit_full_lint: bool,
) -> Result<EngramVerificationRecordBody, EngramVerificationRecordBuildError> {
    if let Some(start) = registration.declared_native.as_ref() {
        return engram_verification_record_native_body(registration, request, results, start)
            .map_err(Into::into);
    }
    if !test_run_request_is_committed_input(request) {
        return Err("the run is not a committed-input run".into());
    }
    if !engram_verification_record_results_are_terminal(registration, results) {
        return Err("the run has no terminal result".into());
    }
    let input = TestRunCommittedInput::read(results)
        .ok_or_else(|| "the run records no committed input".to_owned())?;
    let commit = input
        .commit
        .clone()
        .filter(|_| input.clean_before)
        .ok_or_else(|| "the run was refused before any stage ran".to_owned())?;
    let (Some(outcome), Some(after)) = (input.outcome, input.after.as_ref()) else {
        return Err("the run records no post-run classification".into());
    };
    let mode = engram_verification_record_mode(request);
    let planned = engram_verification_record_planned_argv(request);
    let test_stages = engram_launcher_test_stages(request);
    let mut checks = Vec::new();
    for stage in results
        .get("stages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let check =
            engram_verification_record_check(stage, &planned, mode, &test_stages, admit_full_lint)?;
        if checks
            .iter()
            .any(|earlier: &EngramVerificationRecordCheck| earlier.stage == check.stage)
        {
            return Err(format!("stage {} is recorded twice", check.stage).into());
        }
        checks.push(check);
    }
    if checks.is_empty() {
        return Err("the run records no stage".into());
    }
    let historical = retained_input
        .is_some_and(|input| matches!(input, EngramVerificationRecordInput::Commit { .. }));
    let has_source = request.get("sourceId").is_some()
        || results.get("sourceIdBefore").is_some()
        || results.get("sourceIdAfter").is_some();
    let endpoints = if has_source {
        let admitted = test_run_source_id(request.get("sourceId"))
            .ok_or("the admitted owner source_id is unavailable")?;
        let (before, after) = test_run_source_endpoints(results)
            .ok_or("the owner source_id endpoints are unavailable")?;
        match (admitted.compare(&before), before.compare(&after)) {
            (None, _) | (_, None) => {
                return Err(
                    "the owner source_id formats across the run boundaries are incomparable".into(),
                );
            }
            (Some(true), Some(true)) if before.commit == commit => {}
            _ => return Err("the owner source_id differs across the run boundaries".into()),
        }
        if !before.is_clean() {
            return Err("the owner source_id contradicts the clean committed input".into());
        }
        Some((before, after))
    } else {
        None
    };
    let (record_input, post_run) = if !historical {
        // SourceId carries no legacy classification fields. Retain the
        // ordinary committed-input policy even when rebuilding a held receipt.
        if outcome != TestRunCommittedInputOutcome::Clean || !after.clean || !after.paths.is_empty()
        {
            return Err("the run's post-run committed input is not clean".into());
        }
        let (before, after) = endpoints.ok_or("the run records no complete owner source_id")?;
        (
            EngramVerificationRecordInput::SourceId { source_id: before },
            EngramVerificationRecordPostRun::SourceId(EngramVerificationRecordSourcePostRun {
                source_id: after,
            }),
        )
    } else {
        // A retained commit body keeps its historical shape, without
        // inventing equivalence with a new SourceId or rewriting its bytes.
        (
            EngramVerificationRecordInput::Commit { commit },
            EngramVerificationRecordPostRun::Commit(EngramVerificationRecordCommitPostRun {
                outcome,
                clean_before: input.clean_before,
                clean_after: after.clean,
                dirty_paths: after.paths.iter().map(|path| path.path.clone()).collect(),
                disposition: None,
            }),
        )
    };
    let body = engram_verification_record_envelope(
        registration,
        request,
        results,
        record_input,
        post_run,
        checks,
    )?;
    engram_verification_record_frame_bound(
        &body,
        &registration.run_id,
        "verification_frame_too_large",
    )?;
    Ok(body)
}

fn engram_verification_record_native_body(
    registration: &TestRunRegistration,
    request: &Value,
    results: &Value,
    start: &DeclaredRunReservation,
) -> Result<EngramVerificationRecordBody, String> {
    let terminal = registration
        .declared_terminal
        .as_ref()
        .ok_or("the host has not confirmed the native terminal")?;
    let after = terminal.source.as_ref().ok_or_else(|| {
        format!(
            "native source_id after the run is unavailable: {}",
            terminal
                .source_refusal
                .as_deref()
                .unwrap_or("owner measurement unavailable")
        )
    })?;
    let digest =
        serde_json::to_vec_pretty(results).map_err(|_| "native results cannot be encoded")?;
    let input = EngramVerificationRecordInput::SourceId {
        source_id: start.source.source_id.clone(),
    };
    let post_run =
        EngramVerificationRecordPostRun::SourceId(EngramVerificationRecordSourcePostRun {
            source_id: after.source_id.clone(),
        });
    if terminal.results_digest != file_content_hash(&digest)
        || registration.registered_at != start.registered_at
        || !start.accepts_registration_binding(registration.work_binding.as_ref())
        || registration.named_root.as_ref() != Some(&start.named)
        || registration.authority_store.as_ref() != Some(&start.store)
        || registration.source_owner_selection() != Some(start.source.source_owner.selection())
        || registration.request_identity != start.request_identity
        || test_run_registration_identity(request).ok().as_ref() != Some(&start.request_identity)
        || request.get("input").and_then(Value::as_str) != Some("source_id")
        || request.get("nativeSourceId") != Some(&json!(start.source.source_id))
        || after.root != start.source.root
        || results.get("input")
            != Some(&serde_json::to_value(&input).map_err(|error| error.to_string())?)
        || results.get("post_run")
            != Some(&serde_json::to_value(&post_run).map_err(|error| error.to_string())?)
    {
        return Err("native terminal does not match its host reservation".to_owned());
    }
    match start.source.source_id.compare(&after.source_id) {
        Some(true) => {}
        Some(false) => {
            return Err(engram_source_id_change_detail(
                &engram_source_id_differences(&start.source.source_id, &after.source_id),
            ));
        }
        None => return Err("native source_id formats are incomparable".to_owned()),
    }
    if results.get("nativeEligible").and_then(Value::as_bool) != Some(true) {
        return Err("native run is ineligible under its host authority checks".to_owned());
    }
    if !engram_verification_record_results_are_terminal(registration, results) {
        return Err("the native run has no terminal result".to_owned());
    }
    if results
        .get("stages")
        .and_then(Value::as_array)
        .is_none_or(|stages| {
            stages.len() != 1 || stages[0].get("name").and_then(Value::as_str) != Some("focused")
        })
    {
        return Err("the native run does not have its single original stage".to_owned());
    }
    let body = engram_verification_record_envelope(
        registration,
        request,
        results,
        input,
        post_run,
        vec![terminal.check.clone()],
    )?;
    // Reuse the control transport's operation-specific frame bound. Keep the full
    // identity and a named refusal instead of sending a shortened record or
    // letting a permanent oversize frame become a transport retry.
    engram_verification_record_frame_bound(
        &body,
        &registration.run_id,
        "native_verification_frame_too_large",
    )?;
    Ok(body)
}

pub(crate) fn engram_verification_record_frame_bound(
    body: &EngramVerificationRecordBody,
    run_id: &str,
    code: &str,
) -> Result<(), String> {
    let frame = EngramControlRequest::VerificationRecord {
        operation_key: engram_verification_record_key(run_id),
        record: serde_json::to_value(body).map_err(|_| "the record cannot be encoded")?,
    };
    let bytes = serde_json::to_vec(&frame).map_err(|_| "the record frame cannot be encoded")?;
    let framed_len = bytes.len().saturating_add(1); // The transport writes one LF.
    let limit = engram_control_request_frame_limit(&frame);
    if framed_len > limit {
        return Err(format!(
            "{code}: {framed_len} bytes exceeds the {limit} byte verification frame"
        ));
    }
    Ok(())
}

fn engram_verification_record_envelope(
    registration: &TestRunRegistration,
    request: &Value,
    results: &Value,
    input: EngramVerificationRecordInput,
    post_run: EngramVerificationRecordPostRun,
    checks: Vec<EngramVerificationRecordCheck>,
) -> Result<EngramVerificationRecordBody, String> {
    let binding = registration
        .work_binding
        .clone()
        .ok_or("the run is not bound to a claim")?;
    let root = registration
        .named_root
        .as_ref()
        .ok_or("the run names no root")?;
    let mode = engram_verification_record_mode(request);
    let run_outcome = if results.get("interrupted").and_then(Value::as_bool) == Some(true)
        || checks
            .iter()
            .any(|check| check.outcome == EngramVerificationRecordCheckOutcome::Indeterminate)
    {
        EngramVerificationRecordRunOutcome::Indeterminate
    } else if results.get("state").and_then(Value::as_str) == Some("passed")
        && checks
            .iter()
            .all(|check| check.outcome == EngramVerificationRecordCheckOutcome::Passed)
    {
        EngramVerificationRecordRunOutcome::Passed
    } else {
        EngramVerificationRecordRunOutcome::Failed
    };
    Ok(EngramVerificationRecordBody {
        registration: EngramVerificationRecordRegistration {
            host_run_id: registration.run_id.clone(),
            request_identity: registration.request_identity.clone(),
            registered_at: registration.registered_at.clone(),
            initiating_session_id: registration.initiating_session_id.clone(),
            owning_session_id: Some(registration.owning_session_id.clone()),
            binding,
            root: EngramVerificationRecordRoot {
                workspace_id: root.workspace_id.clone(),
                generation: i64::try_from(root.generation)
                    .ok()
                    .filter(|generation| *generation > 0)
                    .ok_or_else(|| "the run's root generation is not a positive i64".to_owned())?,
                state: EngramVerificationRecordRootState::Named,
            },
        },
        input,
        run: EngramVerificationRecordRun {
            mode,
            command: engram_verification_record_command_text(
                &engram_verification_record_recorded_command(request, results)
                    .unwrap_or_else(|| engram_verification_record_run_command(mode, request)),
            ),
            started_at: test_run_str(request, "started")
                .or_else(|| test_run_str(results, "started"))
                .ok_or_else(|| "the run records no start".to_owned())?,
            finished_at: test_run_str(results, "ended")
                .ok_or_else(|| "the run records no end".to_owned())?,
            outcome: run_outcome,
        },
        checks,
        post_run,
    })
}

/// The persisted text of `body`: its JSON value, serialized once. Reading
/// that text back and serializing the value again gives the same bytes,
/// whatever map order serde_json was built with.
pub(crate) fn engram_verification_record_text(
    body: &EngramVerificationRecordBody,
) -> Result<String, String> {
    serde_json::to_value(body)
        .and_then(|value| serde_json::to_string(&value))
        .map_err(|error| format!("the record does not serialize: {error}"))
}

/// The frozen record in `text`, only when it reads back to exactly `text`.
pub(crate) fn engram_verification_record_parse(
    text: &str,
) -> Option<(Value, EngramVerificationRecordBody)> {
    let record: Value = serde_json::from_str(text).ok()?;
    if !record.is_object() || serde_json::to_string(&record).ok()?.as_str() != text {
        return None;
    }
    let body: EngramVerificationRecordBody = serde_json::from_value(record.clone()).ok()?;
    // A typed comparison alone would ignore unknown fields while the raw
    // value is flattened into the outgoing request. Preserve the file, but
    // refuse to send or settle any body that carries such extra fields.
    if serde_json::to_value(&body).ok()? != record {
        return None;
    }
    Some((record, body))
}
