// Run waits (docs/features/test-runs.md, slice 2 "Run waits"): a session
// registers a wait on test runs, ends its turn, stays available to the user,
// and is resumed with one bounded prompt when the runs settle.
//
// Owns: the wait record and its wire types, registration (validation, root
// sessions only, the bounded forced rescan, the 48 KiB bound on mandatory
// prompt content), the settle rule, the resume prompt and its budgets,
// consuming waits (completed, Stop, a removed or unavailable session), and
// dispatching resumes. The prompt
// queue and its dispatch rules are the delegation-wait ones
// (`queue_native_wait_resume_locked`), reused unchanged.
//
// Does not own: the index (index.rs, whose rescan thread refreshes waits
// after each scan and exempts their runs from retention), delegation waits
// (delegations/waits.rs, not widened), the card (cards.rs), or the
// waiting indicator (ui/).
//
// New module, not split from another file.

use crate::delegations::{
    DELEGATION_WAIT_RESUME_TRUNCATED_MARKER, DelegationWaitParentEligibility,
    DelegationWaitQueueResult, MAX_DELEGATION_TITLE_CHARS, WaitRefreshBatchState,
    delegation_wait_parent_eligibility_locked, non_empty_trimmed,
    queue_native_wait_resume_in_batch_locked, truncate_to_byte_limit_with_marker,
};
use crate::engram::check::engram_unassociated_launch_remedy;
use crate::engram::verification_record::{
    TestRunVerificationAck, engram_verification_record_registration_bound,
    engram_verification_record_unassociable_locked,
};
use crate::paths::normalize_optional_identifier;
use crate::prompt_queue::wait_delivery::{self, Source};
use crate::state::{AppState, StateInner};
use crate::test_run::cards::{
    TestRunCardFailure, TestRunCardFailurePhase, TestRunCardFailureRead, TestRunCardUnknownReason,
    test_run_card_cut, test_run_failure_read,
};
use crate::test_run::observations::test_run_observation_summary;
use crate::test_run::registration::{TestRunRegistration, test_run_matching_registration};
use crate::test_run::remote_waits::{
    RemoteTestRunWaitLabel, remote_test_run_reference, remote_test_run_wait_label,
    remote_test_run_wait_section, remote_test_run_wait_verdict,
};
use crate::test_run::{
    TestRunDisk, TestRunJson, TestRunRead, TestRunWaitEvidence, test_run_read_json,
};
use crate::test_run::{
    TestRunPreset, TestRunStageState, TestRunState, TestRunSummary, TestRunUnknownReason,
    test_run_effective_project_id,
};
use crate::turns::stamp_now;
use crate::wire::{ApiError, ApiErrorKind, DelegationWaitMode, DeltaEvent};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path as FsPath, PathBuf};
#[cfg(test)]
use std::sync::Arc;
#[cfg(not(test))]
use std::sync::mpsc;
#[cfg(not(test))]
use std::time::Duration;
use uuid::Uuid;

#[cfg(test)]
thread_local! {
    /// Deterministic test hook invoked after `refresh_test_run_waits` commits
    /// and unlocks `StateInner`, immediately before `dispatch_test_run_wait_resumes`.
    pub(crate) static TEST_BEFORE_TEST_RUN_WAIT_DISPATCH: std::cell::RefCell<
        Option<Arc<dyn Fn() + Send + Sync>>,
    > = const { std::cell::RefCell::new(None) };
}

/// Most runs one wait may name.
const MAX_TEST_RUN_WAIT_RUNS: usize = 16;
/// Every run's header and commands must fit this, which leaves room for
/// excerpts in the resume prompt.
const TEST_RUN_WAIT_MANDATORY_MAX_BYTES: usize = 48 * 1024;
/// The whole resume prompt.
pub(crate) const TEST_RUN_WAIT_PROMPT_MAX_BYTES: usize = 64 * 1024;
/// One run's failure excerpt, at most.
pub(crate) const TEST_RUN_WAIT_EXCERPT_MAX_BYTES: usize = 8 * 1024;
mod wait_observations;
pub(crate) use wait_observations::*;
mod wait_records;
use wait_records::*;
pub(crate) use wait_records::{
    test_run_wait_label_registration_any_locked, test_run_wait_record_verdict_effective_locked,
};
/// How long registration waits for the forced rescan when an id is unknown.
#[cfg(not(test))]
const TEST_RUN_WAIT_FORCED_RESCAN_BOUND: Duration = Duration::from_secs(1);

/// `any` or `all`, the same values and default as a delegation wait.
pub(crate) type TestRunWaitMode = DelegationWaitMode;

/// A run's immutable registration identity, so a resume after the run left
/// the index still names its evidence, plus its bounded settlement progress.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunWaitRunLabel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote: Option<RemoteTestRunWaitLabel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observation: Option<TestRunWaitObservationLabel>,
    pub(crate) run_id: String,
    pub(crate) run_dir: String,
    pub(crate) preset: TestRunPreset,
    pub(crate) worktree: String,
    pub(crate) owner_session_id: Option<String>,
    pub(crate) started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) locator_identity: Option<String>,
    /// Admitted from durable registration while the artifact index lagged.
    #[serde(default)]
    pub(crate) registration_backed: bool,
    #[serde(default)]
    pub(crate) registration_progress: TestRunWaitRegistrationProgress,
}

/// Pre-index observations belong to this wait and leave with it. Persisting
/// them preserves publication history and the indexed handoff across restart.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunWaitRegistrationProgress {
    pub(crate) indexed: bool,
    results_seen: bool,
    unreadable_reads: u8,
    /// Runtime ordering only: no in-flight read survives restart. Every
    /// accepted observation, including a no-op success, advances this fence.
    #[serde(skip)]
    pub(crate) generation: u64,
    /// The wait resumed on this run's verdict while the run's Engram
    /// verification record was still open. The wait stays only to resume
    /// again, naming that record, when it settles, is refused or is left
    /// pending (waits/wait_records.rs).
    #[serde(default)]
    pub(crate) record_follow_up: bool,
    /// Runtime only: the producer's look sequence when this run was marked
    /// (`StateInner::test_run_look_sequence`). A look that found no record
    /// ends the wait only when it began at or after this place, after the run
    /// was known to have finished. A restarted host keeps no look, so every
    /// look it takes counts.
    #[serde(skip)]
    pub(crate) record_follow_up_after: u64,
    /// Runtime only: the place of the producer look this run's wait is
    /// deferring for, set when it first deferred. The wait waits for that one
    /// look only, then decides from what it published (waits/wait_records.rs).
    #[serde(skip)]
    pub(crate) record_deferred_for: Option<u64>,
    /// The wait deferred once for this run's producer look in flight. It
    /// never defers again for a later look of this run, across a restart too
    /// (waits/wait_records.rs).
    #[serde(default)]
    pub(crate) record_deferred: bool,
}

impl TestRunWaitRegistrationProgress {
    fn durable_state(self) -> (bool, bool, u8) {
        (self.indexed, self.results_seen, self.unreadable_reads)
    }
}

/// A pending run wait. It exists only while pending.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunWaitRecord {
    pub(crate) id: String,
    /// The waiting session.
    pub(crate) session_id: String,
    /// Registration order, 1 to 16.
    pub(crate) run_ids: Vec<String>,
    pub(crate) mode: TestRunWaitMode,
    pub(crate) created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    /// Same order as `run_ids`.
    pub(crate) runs: Vec<TestRunWaitRunLabel>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TestRunWaitConsumedReason {
    Completed,
    SessionStopped,
    SessionUnavailable,
    SessionRemoved,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateTestRunWaitRequest {
    pub(crate) run_ids: Vec<String>,
    #[serde(default)]
    pub(crate) mode: TestRunWaitMode,
    #[serde(default)]
    pub(crate) title: Option<String>,
}

/// The registration result: the contract's `{ waitId, runIds, mode }`, plus
/// the record and whether a resume was queued at once (runs already settled).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunWaitResponse {
    pub(crate) revision: u64,
    pub(crate) wait_id: String,
    pub(crate) run_ids: Vec<String>,
    pub(crate) mode: TestRunWaitMode,
    pub(crate) wait: TestRunWaitRecord,
    pub(crate) resume_prompt_queued: bool,
    pub(crate) resume_dispatch_requested: bool,
    pub(crate) server_instance_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) notices: Vec<String>,
}

/// A settled run's verdict, as the resume prompt names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestRunWaitVerdict {
    Pass,
    Fail,
    Unknown(TestRunCardUnknownReason),
    UnknownRegistration(TestRunWaitRegistrationUnknownReason),
    UnknownObservation(TestRunWaitObservationUnknownReason),
    RemoteConflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestRunWaitRegistrationUnknownReason {
    /// The registered run's files could not be read: an unsupported or
    /// oversized artifact, or reads that kept failing.
    ArtifactsUnreadable,
    /// The registered run's directory is gone.
    ArtifactsRemoved,
    RegistrationRetired,
    IdentityChanged,
}

/// Whether a run is settled for a wait, and how. Passed and failed are; so is
/// unknown with `processGone`, and a run no longer indexed whose
/// directory is `gone` (it was indexed at registration, so it left the index
/// after). A run missing from the index whose directory is still there is
/// not settled: a rescan that was in flight at registration may have dropped
/// it before the wait's retention exemption applied, and the next scan
/// indexes it again. Running, unknown with `noPid`, `heartbeatStale`,
/// `resultsUnreadable` or with no reason are not settled either: the run may
/// still finish, and the index retries.
fn test_run_wait_verdict(
    summary: Option<&TestRunSummary>,
    gone: bool,
) -> Option<TestRunWaitVerdict> {
    let Some(summary) = summary else {
        return gone.then_some(TestRunWaitVerdict::Unknown(
            TestRunCardUnknownReason::NotIndexed,
        ));
    };
    match (summary.state, summary.unknown_reason) {
        (TestRunState::Passed, _) => Some(TestRunWaitVerdict::Pass),
        (TestRunState::Failed, _) => Some(TestRunWaitVerdict::Fail),
        (TestRunState::Unknown, Some(reason @ TestRunUnknownReason::ProcessGone)) => {
            Some(TestRunWaitVerdict::Unknown(reason.into()))
        }
        _ => None,
    }
}

/// Each run's verdict, in registration order. `gone` answers, for a run no
/// longer indexed, whether it is gone from disk (`test_run_wait_run_gone`).
pub(crate) fn test_run_wait_verdicts(
    wait: &TestRunWaitRecord,
    summaries: &[Option<&TestRunSummary>],
    gone: impl Fn(&str) -> bool,
) -> Vec<Option<TestRunWaitVerdict>> {
    wait.run_ids
        .iter()
        .zip(summaries)
        .map(|(run_id, summary)| test_run_wait_verdict(*summary, summary.is_none() && gone(run_id)))
        .collect()
}

/// The directory a label's `runDir` names. That is the wire's display path
/// (`test_run_display_path`: native Unix names; forward slashes on Windows).
/// Reconstruct Windows UNC as verbatim for filesystem reads, accepting both
/// current `//server/share/...` and historical `UNC/server/share/...` displays.
pub(crate) fn test_run_fs_path(display: &str) -> PathBuf {
    #[cfg(windows)]
    if let Some(rest) = display
        .strip_prefix("//")
        .or_else(|| display.strip_prefix("UNC/"))
    {
        return PathBuf::from(format!(r"\\?\UNC\{}", rest.replace('/', r"\")));
    }
    PathBuf::from(display)
}

/// What a run the index no longer lists left on disk
/// (`test_run_wait_run_gone`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestRunWaitRunGone {
    /// Its original request can still be indexed: not gone.
    Present,
    /// Its run directory is gone.
    Removed,
    /// Its directory is there, but its files could not be read.
    Unreadable,
    /// Its directory holds another run, or another request for it.
    Replaced,
}

/// Whether a directory is gone, as opposed to unreadable.
fn test_run_wait_directory_removed(path: &FsPath) -> bool {
    fs::metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// A missing index entry stays pending only while its original request can
/// still be indexed. A readable replacement is not evidence for that request.
/// A fenced label tells a removed directory from one whose files could not
/// be read. This complete label and disk comparison runs outside StateInner.
fn test_run_wait_run_gone(label: &TestRunWaitRunLabel) -> TestRunWaitRunGone {
    let run_dir = test_run_fs_path(&label.run_dir);
    if label.request_identity.is_some() {
        let unread = || {
            if test_run_wait_directory_removed(&run_dir) {
                TestRunWaitRunGone::Removed
            } else {
                TestRunWaitRunGone::Unreadable
            }
        };
        return match TestRunDisk::read(&run_dir, None) {
            None => unread(),
            Some(disk) => match test_run_wait_identity(label, &disk) {
                TestRunWaitIdentity::Match => TestRunWaitRunGone::Present,
                TestRunWaitIdentity::Differs => TestRunWaitRunGone::Replaced,
                // Its locator could not be read: no evidence of another run.
                TestRunWaitIdentity::Missing => unread(),
            },
        };
    }
    // Unfenced old labels retain their existing readable-request grace; a
    // request they cannot read counts as gone, as before (they send no
    // record, so how it went is not told apart).
    if matches!(
        test_run_read_json(&run_dir.join("request.json")),
        TestRunJson::Parsed(..)
    ) {
        TestRunWaitRunGone::Present
    } else {
        TestRunWaitRunGone::Removed
    }
}

pub(crate) fn test_run_wait_verdict_label(verdict: Option<TestRunWaitVerdict>) -> String {
    match verdict {
        Some(TestRunWaitVerdict::Pass) => "PASS".to_owned(),
        Some(TestRunWaitVerdict::Fail) => "FAIL".to_owned(),
        Some(TestRunWaitVerdict::RemoteConflict) => {
            "UNKNOWN (conflicting authoritative remote terminals)".to_owned()
        }
        Some(TestRunWaitVerdict::Unknown(reason)) => format!(
            "UNKNOWN ({})",
            match reason {
                TestRunCardUnknownReason::ProcessGone => "process gone",
                TestRunCardUnknownReason::ResultsUnreadable => "results unreadable",
                TestRunCardUnknownReason::NoPid => "no pid recorded",
                TestRunCardUnknownReason::HeartbeatStale =>
                    "heartbeat stale; executor not published",
                TestRunCardUnknownReason::NotIndexed => "not indexed",
            }
        ),
        Some(TestRunWaitVerdict::UnknownRegistration(reason)) => format!(
            "UNKNOWN ({})",
            match reason {
                TestRunWaitRegistrationUnknownReason::ArtifactsUnreadable =>
                    "registered artifacts unreadable",
                TestRunWaitRegistrationUnknownReason::ArtifactsRemoved =>
                    "registered run directory removed",
                TestRunWaitRegistrationUnknownReason::RegistrationRetired => "registration retired",
                TestRunWaitRegistrationUnknownReason::IdentityChanged =>
                    "registered identity changed",
            }
        ),
        Some(TestRunWaitVerdict::UnknownObservation(reason)) => format!(
            "UNKNOWN ({})",
            match reason {
                TestRunWaitObservationUnknownReason::Terminal =>
                    "host-observed execution ended without a verdict",
                TestRunWaitObservationUnknownReason::Interrupted =>
                    "host observation monitoring interrupted",
                TestRunWaitObservationUnknownReason::Unavailable =>
                    "host observation unavailable or identity changed",
            }
        ),
        None => "NOT SETTLED YET".to_owned(),
    }
}

fn test_run_wait_preset_label(preset: TestRunPreset) -> &'static str {
    match preset {
        TestRunPreset::Full => "full",
        TestRunPreset::Focused => "focused",
        TestRunPreset::Live => "live",
    }
}

/// One run's header and commands: never cut. `summary` is the run as
/// indexed now, if it still is; the label is the registration's. `failure`
/// is the first failure read from the run's results.json, when one was.
fn test_run_wait_run_section(
    label: &TestRunWaitRunLabel,
    summary: Option<&TestRunSummary>,
    verdict: Option<TestRunWaitVerdict>,
    failure: Option<&TestRunCardFailure>,
    evidence: Option<&TestRunWaitEvidence>,
    record: Option<&str>,
) -> String {
    if let Some(remote) = &label.remote {
        return remote_test_run_wait_section(label, remote, verdict);
    }
    if label.observation.is_some() {
        return test_run_wait_observation_section(label, summary, verdict);
    }
    let optional = |value: Option<&str>| value.map_or_else(|| "unknown".to_owned(), str::to_owned);
    let run_dir = summary.map_or(label.run_dir.as_str(), |summary| summary.run_dir.as_str());
    let mut lines = vec![
        format!(
            "### Run `{}` ({})",
            label.run_id,
            test_run_wait_preset_label(summary.map_or(label.preset, |summary| summary.preset))
        ),
        format!("- Verdict: {}", test_run_wait_verdict_label(verdict)),
        format!(
            "- Interrupted: {}",
            if summary.is_some_and(|summary| summary.interrupted) {
                "yes"
            } else {
                "no"
            }
        ),
        format!(
            "- Exit code: {}",
            summary
                .and_then(|summary| summary.exit_code)
                .map_or_else(|| "none".to_owned(), |code| code.to_string())
        ),
        format!(
            "- Started: {}",
            optional(
                summary
                    .and_then(|summary| summary.started_at.as_deref())
                    .or(label.started_at.as_deref())
            )
        ),
        format!(
            "- Ended: {}",
            optional(summary.and_then(|summary| summary.ended_at.as_deref()))
        ),
        format!("- Run directory: `{run_dir}`"),
    ];
    if let Some(identity) = &label.request_identity {
        lines.push(format!("- Request identity: `{identity}`"));
    }
    let totals = |counts: Option<[usize; 6]>| {
        counts.map_or_else(
        || "unknown (results unavailable)".to_owned(),
        |[passed, failed, interrupted, running, unrun, unknown]| format!(
            "passed {passed}, failed {failed}, interrupted {interrupted}, running {running}, unrun {unrun}, unknown {unknown}"
        ),
    )
    };
    lines.push(format!(
        "- Stage totals: {}",
        totals(evidence.and_then(|value| value.stages))
    ));
    lines.push(format!(
        "- Preflight totals: {}",
        totals(evidence.and_then(|value| value.preflight))
    ));
    lines.push(format!(
        "- Before/after source_id: {} (boundary comparison only, not host check credit)",
        evidence.map_or("unknown", |value| value.source_comparison)
    ));
    match verdict {
        Some(TestRunWaitVerdict::Fail) => {
            // The read names a preflight check or a stage past the summary's
            // 64; the summary's stages are the fallback when it names none.
            let first = failure
                .map(|failure| (failure.phase, failure.name.as_str()))
                .or_else(|| {
                    summary
                        .and_then(|summary| {
                            summary
                                .stages
                                .iter()
                                .find(|stage| stage.state == TestRunStageState::Failed)
                        })
                        .map(|stage| (TestRunCardFailurePhase::Stage, stage.name.as_str()))
                });
            if let Some((phase, name)) = first {
                let phase = match phase {
                    TestRunCardFailurePhase::Stage => "stage",
                    TestRunCardFailurePhase::Preflight => "preflight",
                };
                lines.push(format!("- First failing: {phase} `{name}`"));
            }
        }
        Some(
            TestRunWaitVerdict::Unknown(_)
            | TestRunWaitVerdict::UnknownRegistration(_)
            | TestRunWaitVerdict::UnknownObservation(_),
        )
        | None => {
            lines.push(format!(
                "- Stage at the last observation: {}",
                summary
                    .and_then(|summary| summary.current_stage.as_deref())
                    .map_or_else(|| "none".to_owned(), |stage| format!("`{stage}`"))
            ));
        }
        Some(TestRunWaitVerdict::Pass | TestRunWaitVerdict::RemoteConflict) => {}
    }
    // Part of the mandatory section, so the excerpt budget never cuts it.
    if let Some(record) = record {
        lines.push(format!("- Verification record: {record}"));
    }
    lines.push(format!(
        "- Inspect: `node scripts/test-launcher.mjs summary \"{run_dir}\"`"
    ));
    // A run whose record is settled or refused finished: nothing to recover.
    if matches!(
        verdict,
        Some(TestRunWaitVerdict::Unknown(_) | TestRunWaitVerdict::UnknownRegistration(_))
    ) && !record.is_some_and(test_run_wait_record_text_final)
    {
        lines.push(format!(
            "- Settle it: `node scripts/test-launcher.mjs recover \"{run_dir}\"` (never a pass)"
        ));
    }
    lines.join("\n")
}

/// The prompt's fixed part: the title, the wait's identity and one overview
/// line per run.
fn test_run_wait_prompt_head(
    wait: &TestRunWaitRecord,
    verdicts: &[Option<TestRunWaitVerdict>],
) -> String {
    let title = wait.title.as_deref().unwrap_or("Test run wait completed");
    let mode = match wait.mode {
        DelegationWaitMode::Any => "any",
        DelegationWaitMode::All => "all",
    };
    let overview = wait
        .runs
        .iter()
        .zip(verdicts)
        .map(|(label, verdict)| {
            format!(
                "- `{}`: {}",
                label.run_id,
                test_run_wait_verdict_label(*verdict)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{title}\n\nWait id: `{}`\nMode: `{mode}`\nSession: `{}`\n\nRuns:\n{overview}\n\nResults:\n",
        wait.id, wait.session_id
    )
}

/// The longest run of consecutive backticks in `text`.
fn test_run_wait_longest_backtick_run(text: &str) -> usize {
    text.split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0)
}

/// The first failure a read found for a run, if it found one.
fn test_run_wait_failure<'a>(
    failures: &'a HashMap<String, TestRunCardFailureRead>,
    run_id: &str,
) -> Option<&'a TestRunCardFailure> {
    match failures.get(run_id) {
        Some(TestRunCardFailureRead::Read {
            failure: Some(failure),
            ..
        }) => Some(failure),
        _ => None,
    }
}

/// The resume prompt. Headers and commands are never cut; each failed run's
/// excerpt gets min(8 KiB, (64 KiB minus everything else) / number of runs).
/// `UNKNOWN` is never phrased as a pass. `verdicts` are the runs' verdicts
/// (`test_run_wait_verdicts`), in registration order. `records` names each
/// recorded run's verification record (waits/wait_records.rs).
pub(crate) fn build_test_run_wait_prompt(
    wait: &TestRunWaitRecord,
    summaries: &[Option<&TestRunSummary>],
    verdicts: &[Option<TestRunWaitVerdict>],
    failures: &HashMap<String, TestRunCardFailureRead>,
    evidence: &HashMap<String, TestRunWaitEvidence>,
    records: &HashMap<String, String>,
) -> String {
    let head = test_run_wait_prompt_head(wait, verdicts);
    let sections: Vec<String> = wait
        .runs
        .iter()
        .zip(summaries)
        .zip(verdicts)
        .map(|((label, summary), verdict)| {
            test_run_wait_run_section(
                label,
                *summary,
                *verdict,
                test_run_wait_failure(failures, &label.run_id),
                evidence.get(&label.run_id),
                records.get(&label.run_id).map(String::as_str),
            )
        })
        .collect();
    let separator = "\n\n---\n\n";
    let mandatory = head.len()
        + sections.iter().map(String::len).sum::<usize>()
        + separator.len() * sections.len();
    let per_run = (TEST_RUN_WAIT_PROMPT_MAX_BYTES.saturating_sub(mandatory)
        / wait.runs.len().max(1))
    .min(TEST_RUN_WAIT_EXCERPT_MAX_BYTES);
    let parts: Vec<String> = sections
        .into_iter()
        .zip(&wait.runs)
        .zip(verdicts)
        .map(|((section, label), verdict)| {
            if label.remote.is_some()
                || label.observation.is_some()
                || *verdict != Some(TestRunWaitVerdict::Fail)
            {
                return section;
            }
            let failure = test_run_wait_failure(failures, &label.run_id);
            let excerpt = failure.map_or("", |failure| failure.excerpt.as_str());
            // Longer than any run of backticks in the excerpt, so test output
            // that contains a fence cannot close this one.
            let fence = "`".repeat(test_run_wait_longest_backtick_run(excerpt).max(2) + 1);
            // The fences and their label, with the longest note, are part of
            // the excerpt's budget.
            let frame = "\n\nDiagnostics (first failure) (cut):\n\n\n".len() + 2 * fence.len();
            if excerpt.is_empty() || per_run <= frame {
                return format!(
                    "{section}\n\nDiagnostics: not available here; see the summary command above."
                );
            }
            let (excerpt, cut) = test_run_card_cut(excerpt, per_run - frame);
            // Cut here, or already cut before: the launcher caps diagnostics,
            // and the read caps them at 8 KiB.
            let note = if cut || failure.is_some_and(|failure| failure.truncated) {
                " (cut)"
            } else {
                ""
            };
            format!("{section}\n\nDiagnostics (first failure){note}:\n{fence}\n{excerpt}\n{fence}")
        })
        .collect();
    let prompt = format!("{head}{}", parts.join(separator));
    // Defence in depth; the budgets above already keep it within the cap.
    truncate_to_byte_limit_with_marker(
        prompt,
        TEST_RUN_WAIT_PROMPT_MAX_BYTES,
        DELEGATION_WAIT_RESUME_TRUNCATED_MARKER,
    )
}

/// Whether a wait's runs are settled for its mode, from their verdicts.
fn test_run_wait_satisfied(
    wait: &TestRunWaitRecord,
    verdicts: &[Option<TestRunWaitVerdict>],
) -> bool {
    let settled = verdicts.iter().filter(|verdict| verdict.is_some()).count();
    match wait.mode {
        DelegationWaitMode::Any => settled > 0,
        DelegationWaitMode::All => settled == wait.runs.len(),
    }
}

fn test_run_wait_summaries(
    inner: &StateInner,
    wait: &TestRunWaitRecord,
) -> Vec<Option<TestRunSummary>> {
    wait.runs
        .iter()
        .map(|label| {
            if label.remote.is_some() {
                return None;
            }
            if label.observation.is_some() {
                return test_run_wait_matching_observation(inner, label)
                    .map(|row| test_run_observation_summary(inner, row));
            }
            inner
                .test_runs
                .find(&label.run_id)
                .filter(|entry| test_run_wait_identity_matches(label, &entry.disk))
                .map(|entry| entry.summary.clone())
        })
        .collect()
}

/// What a disk read says of a fenced label's identity: the run, request and
/// locator it was admitted with (`Match`); positively another run, request or
/// locator (`Differs`); or a read that could not establish the locator, as
/// when resolving the run's path failed just then (`Missing`), which is no
/// evidence of a replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestRunWaitIdentity {
    Match,
    Differs,
    Missing,
}

pub(crate) fn test_run_wait_identity(
    label: &TestRunWaitRunLabel,
    disk: &TestRunDisk,
) -> TestRunWaitIdentity {
    let Some(identity) = label.request_identity.as_ref() else {
        return TestRunWaitIdentity::Match;
    };
    if disk.run_id != label.run_id
        || disk.request_identity.as_ref() != Some(identity)
        || label.locator_identity.is_none()
    {
        return TestRunWaitIdentity::Differs;
    }
    match &disk.locator_identity {
        None => TestRunWaitIdentity::Missing,
        Some(locator) if label.locator_identity.as_ref() == Some(locator) => {
            TestRunWaitIdentity::Match
        }
        Some(_) => TestRunWaitIdentity::Differs,
    }
}

pub(crate) fn test_run_wait_identity_matches(
    label: &TestRunWaitRunLabel,
    disk: &TestRunDisk,
) -> bool {
    // Keep the run/request/locator fence. Source equality uses the launcher's
    // own observations, without an independent parent-held expected value.
    label.request_identity.as_ref().is_none_or(|identity| {
        disk.request_identity.as_ref() == Some(identity)
            && label.locator_identity.is_some()
            && label.locator_identity == disk.locator_identity
    })
}

/// The durable launch that supplied this label must still be the same one.
/// No filesystem access is needed while holding StateInner.
fn test_run_wait_registration_matches(
    label: &TestRunWaitRunLabel,
    row: &TestRunRegistration,
) -> bool {
    label.run_id == row.run_id
        && label.request_identity.as_ref() == Some(&row.request_identity)
        && label.locator_identity.is_some()
        && label.locator_identity == row.locator_identity
        && label.run_dir == row.run_directory
        && label.owner_session_id.as_deref() == Some(row.owning_session_id.as_str())
        && row.owning_session_id == row.initiating_session_id
        && label.started_at == row.started_at
}

/// Use the disk owner's bounded read/classification. Unlike its index cache,
/// a wait needs only publication history and a failure count, not old results.
fn test_run_wait_registration_observation(
    label: &TestRunWaitRunLabel,
) -> (
    TestRunWaitRegistrationProgress,
    Option<TestRunWaitRegistrationUnknownReason>,
) {
    let path = test_run_fs_path(&label.run_dir);
    let mut progress = label.registration_progress;
    let mut transient = false;
    let mut reason = None;
    match TestRunDisk::read_classified(&path, None) {
        TestRunRead::Run(disk) => {
            let identity = test_run_wait_identity(label, &disk);
            if identity == TestRunWaitIdentity::Differs {
                reason = Some(TestRunWaitRegistrationUnknownReason::IdentityChanged);
            } else if identity == TestRunWaitIdentity::Missing || disk.read_failures > 0 {
                // A locator that could not be resolved just now is a failed
                // read, never taken for another run.
                transient = true;
            } else if disk.results.is_some() {
                progress.results_seen = true;
            } else if disk.results_stamp.is_some() {
                // A stamped, unparsed result with no read failure is TooLarge:
                // the disk owner classifies it as deterministic, without grace.
                reason = Some(TestRunWaitRegistrationUnknownReason::ArtifactsUnreadable);
            } else {
                transient = progress.results_seen;
            }
        }
        TestRunRead::Pending => {
            // A removed directory is deterministic; a missing/malformed
            // request in an existing directory may be a replacement race.
            if test_run_wait_directory_removed(&path) {
                reason = Some(TestRunWaitRegistrationUnknownReason::ArtifactsRemoved);
            } else {
                transient = true;
            }
        }
        TestRunRead::Unsupported => {
            reason = Some(TestRunWaitRegistrationUnknownReason::ArtifactsUnreadable);
        }
    }
    (reason, transient) = test_run_wait_registration_read_outcome(&path, reason, transient);
    progress.unreadable_reads = if transient {
        progress.unreadable_reads.saturating_add(1).min(2)
    } else {
        0
    };
    if progress.unreadable_reads >= 2 {
        reason = Some(TestRunWaitRegistrationUnknownReason::ArtifactsUnreadable);
    }
    progress.generation = progress.generation.saturating_add(1);
    (progress, reason)
}

/// What a registered-path read came to, once a removal that raced it is
/// told apart: a read that failed, or found another run, in a directory that
/// is gone by now read a directory being removed, so the run's directory was
/// removed, whatever the read made of it.
pub(crate) fn test_run_wait_registration_read_outcome(
    path: &FsPath,
    reason: Option<TestRunWaitRegistrationUnknownReason>,
    transient: bool,
) -> (Option<TestRunWaitRegistrationUnknownReason>, bool) {
    let failed = transient
        || matches!(
            reason,
            Some(
                TestRunWaitRegistrationUnknownReason::ArtifactsUnreadable
                    | TestRunWaitRegistrationUnknownReason::IdentityChanged
            )
        );
    if failed && test_run_wait_directory_removed(path) {
        return (
            Some(TestRunWaitRegistrationUnknownReason::ArtifactsRemoved),
            false,
        );
    }
    (reason, transient)
}

/// Removes every pending run wait of a session whose turn the user stopped.
/// Runs and cards stay; nothing reactivates on its own.
pub(crate) fn consume_test_run_waits_for_stopped_session_locked(
    inner: &mut StateInner,
    session_id: &str,
) -> Vec<TestRunWaitRecord> {
    let (stopped, remaining): (Vec<_>, Vec<_>) = std::mem::take(&mut inner.test_run_waits)
        .into_iter()
        .partition(|wait| wait.session_id == session_id);
    *inner.test_run_waits = remaining;
    if !stopped.is_empty() {
        // A run no wait names any longer can become compaction-eligible.
        inner.test_runs.compaction_examined_revision = None;
    }
    stopped
}

/// Where registration's validation failed.
enum TestRunWaitValidation {
    /// A run id is not in the index: worth one forced rescan.
    Unknown(String),
    Rejected(ApiError),
}

impl AppState {
    pub(crate) fn publish_test_run_waits_consumed(
        &self,
        inner: &StateInner,
        revision: u64,
        waits: &[TestRunWaitRecord],
        reason: TestRunWaitConsumedReason,
    ) {
        for wait in waits {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::TestRunWaitConsumed {
                    revision,
                    server_instance_id: self.server_instance_id.clone(),
                    wait_id: wait.id.clone(),
                    session_id: wait.session_id.clone(),
                    reason,
                },
            );
        }
    }

    /// Registers a run wait for `session_id`, the caller.
    pub(crate) fn create_test_run_wait(
        &self,
        session_id: &str,
        request: CreateTestRunWaitRequest,
    ) -> Result<TestRunWaitResponse, ApiError> {
        self.create_test_run_wait_with(session_id, request, &|| self.rescan_test_runs_bounded())
    }

    /// `create_test_run_wait` with the forced rescan injected, so tests fix
    /// liveness.
    pub(crate) fn create_test_run_wait_with(
        &self,
        session_id: &str,
        request: CreateTestRunWaitRequest,
        forced_rescan: &dyn Fn(),
    ) -> Result<TestRunWaitResponse, ApiError> {
        let session_id = normalize_optional_identifier(Some(session_id))
            .ok_or_else(|| ApiError::bad_request("session id is required"))?
            .to_owned();
        let run_ids = normalize_test_run_wait_ids(request.run_ids)?;
        let title = request.title.as_deref().and_then(non_empty_trimmed);
        if title
            .as_ref()
            .is_some_and(|value| value.chars().count() > MAX_DELEGATION_TITLE_CHARS)
        {
            return Err(ApiError::bad_request(format!(
                "test run wait title must be at most {MAX_DELEGATION_TITLE_CHARS} characters"
            )));
        }
        let mode = request.mode;
        let build =
            |inner: &StateInner| -> std::result::Result<TestRunWaitRecord, TestRunWaitValidation> {
                match delegation_wait_parent_eligibility_locked(inner, &session_id) {
                    DelegationWaitParentEligibility::Eligible => {}
                    DelegationWaitParentEligibility::Missing => {
                        return Err(TestRunWaitValidation::Rejected(
                            ApiError::local_session_missing(),
                        ));
                    }
                    DelegationWaitParentEligibility::Unavailable => {
                        return Err(TestRunWaitValidation::Rejected(ApiError::conflict(
                            "the waiting session is archived; unarchive it before waiting on runs",
                        )));
                    }
                }
                let index = inner
                    .find_visible_session_index(&session_id)
                    .expect("an eligible session is visible");
                // Root sessions only, the mailbox rule: a delegation child that
                // ended its turn to wait would read as finished to its parent,
                // then start a new turn when resumed. A child runs its gates in
                // the foreground instead.
                if inner.sessions[index].session.parent_delegation_id.is_some()
                    || inner
                        .find_delegation_index_by_child_session_id(&session_id)
                        .is_some()
                {
                    return Err(TestRunWaitValidation::Rejected(ApiError::bad_request(
                        "only a root session can wait on test runs; a delegation child runs its gates in the foreground",
                    )));
                }
                let Some(project_id) = inner.sessions[index].session.project_id.clone() else {
                    return Err(TestRunWaitValidation::Rejected(ApiError::bad_request(
                        "the waiting session has no project; only a session in a project can wait on its runs",
                    )));
                };
                let mut runs = Vec::with_capacity(run_ids.len());
                for run_id in &run_ids {
                    if let Some((host, native_run)) = remote_test_run_reference(run_id)
                        .map_err(TestRunWaitValidation::Rejected)?
                    {
                        runs.push(
                            remote_test_run_wait_label(
                                inner,
                                index,
                                &project_id,
                                run_id,
                                &host,
                                &native_run,
                            )
                            .map_err(TestRunWaitValidation::Rejected)?,
                        );
                        continue;
                    }
                    if let Some(row) = test_run_wait_exact_observation(inner, run_id) {
                        if row.summary.project_id.as_deref() != Some(project_id.as_str()) {
                            return Err(TestRunWaitValidation::Rejected(ApiError::bad_request(
                                format!(
                                    "test run `{run_id}` is not in the waiting session's project"
                                ),
                            )));
                        }
                        runs.push(test_run_wait_observation_run_label(row));
                        continue;
                    }
                    let Some(entry) = inner.test_runs.find(run_id) else {
                        if let Some(row) = inner.test_run_registrations.get(run_id) {
                            if row
                                .project_id
                                .as_deref()
                                .is_some_and(|id| id != project_id.as_str())
                            {
                                return Err(TestRunWaitValidation::Rejected(
                                    ApiError::bad_request(format!(
                                        "test run `{run_id}` is not in the waiting session's project"
                                    )),
                                ));
                            }
                            if !inner.test_runs.registered.contains(run_id)
                                || row.project_id.is_none()
                                || row.locator_identity.is_none()
                                || row.request_identity.is_empty()
                                || row.owning_session_id != row.initiating_session_id
                            {
                                return Err(TestRunWaitValidation::Rejected(ApiError::conflict(format!(
                                "test_run_wait_registration_unavailable: test run `{run_id}` has no confirmed durable project/request/native-locator identity; retain the run and report its registration status"
                            )).with_kind(ApiErrorKind::TestRunWaitRegistrationUnavailable)));
                            }
                            runs.push(TestRunWaitRunLabel {
                                remote: None,
                                observation: None,
                                run_id: run_id.clone(),
                                run_dir: row.run_directory.clone(),
                                preset: row.preset,
                                worktree: row.worktree.clone(),
                                owner_session_id: Some(row.owning_session_id.clone()),
                                started_at: row.started_at.clone(),
                                request_identity: Some(row.request_identity.clone()),
                                locator_identity: row.locator_identity.clone(),
                                registration_backed: true,
                                registration_progress: TestRunWaitRegistrationProgress::default(),
                            });
                            continue;
                        }
                        return Err(TestRunWaitValidation::Unknown(run_id.clone()));
                    };
                    let summary = &entry.summary;
                    if test_run_effective_project_id(inner, entry).as_deref()
                        != Some(project_id.as_str())
                    {
                        return Err(TestRunWaitValidation::Rejected(ApiError::bad_request(
                            format!("test run `{run_id}` is not in the waiting session's project"),
                        )));
                    }
                    if entry.disk.locator_identity.is_none() {
                        return Err(TestRunWaitValidation::Rejected(ApiError::bad_request(
                            "test run native locator identity is unavailable",
                        )));
                    }
                    if inner.test_runs.registered.contains(run_id)
                        && inner.test_run_registrations.contains_key(run_id)
                        && test_run_matching_registration(inner, &entry.disk).is_none()
                    {
                        return Err(TestRunWaitValidation::Rejected(ApiError::bad_request(
                            format!(
                                "test run `{run_id}` index conflicts with its durable registration; retain the original run and report the identity conflict"
                            ),
                        )));
                    }
                    runs.push(TestRunWaitRunLabel {
                        remote: None,
                        observation: None,
                        run_id: run_id.clone(),
                        run_dir: summary.run_dir.clone(),
                        preset: summary.preset,
                        worktree: summary.worktree.clone(),
                        owner_session_id: summary.owner_session_id.clone(),
                        started_at: summary.started_at.clone(),
                        request_identity: entry.disk.request_identity.clone(),
                        locator_identity: entry.disk.locator_identity.clone(),
                        registration_backed: false,
                        registration_progress: TestRunWaitRegistrationProgress::default(),
                    });
                }
                let wait = TestRunWaitRecord {
                    id: format!("test-run-wait-{}", Uuid::new_v4()),
                    session_id: session_id.clone(),
                    run_ids: run_ids.clone(),
                    mode,
                    created_at: stamp_now(),
                    title: title.clone(),
                    runs,
                };
                // Headers and commands are never cut, so they must leave room for
                // excerpts: measured with the longest verdict label.
                let worst_verdict = Some(TestRunWaitVerdict::Unknown(
                    TestRunCardUnknownReason::HeartbeatStale,
                ));
                let worst: Vec<_> = wait
                    .runs
                    .iter()
                    .map(|label| {
                        if label.observation.is_some() {
                            Some(TestRunWaitVerdict::UnknownObservation(
                                TestRunWaitObservationUnknownReason::Unavailable,
                            ))
                        } else {
                            worst_verdict
                        }
                    })
                    .collect();
                let record_bound = test_run_wait_record_mandatory_bound();
                let mandatory = test_run_wait_prompt_head(&wait, &worst).len()
                    + wait
                        .runs
                        .iter()
                        .zip(&worst)
                        .map(|(label, verdict)| {
                            test_run_wait_run_section(
                                label,
                                inner
                                    .test_runs
                                    .find(&label.run_id)
                                    .map(|entry| &entry.summary),
                                *verdict,
                                None,
                                Some(&TestRunWaitEvidence::mandatory_bound()),
                                // Only a run that sends a record names one.
                                inner
                                    .test_run_registrations
                                    .get(&label.run_id)
                                    .is_some_and(engram_verification_record_registration_bound)
                                    .then_some(record_bound.as_str()),
                            )
                            .len()
                            .max(if label.remote.is_some() { 4096 } else { 0 })
                                + 8
                        })
                        .sum::<usize>();
                if mandatory > TEST_RUN_WAIT_MANDATORY_MAX_BYTES {
                    return Err(TestRunWaitValidation::Rejected(ApiError::bad_request(
                        format!(
                            "the wait's run headers and commands need {mandatory} bytes, over the {TEST_RUN_WAIT_MANDATORY_MAX_BYTES}-byte limit; wait on fewer runs"
                        ),
                    )));
                }
                Ok(wait)
            };
        let validated = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            build(&inner)
        };
        // Durable registrations need no rescan to admit their wait. An id
        // absent from both registration and index gets one bounded rescan.
        if let Err(TestRunWaitValidation::Unknown(_)) = validated {
            forced_rescan();
        }
        let (revision, wait) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let wait = match build(&inner) {
                Ok(wait) => wait,
                Err(TestRunWaitValidation::Unknown(run_id)) => {
                    if run_id.starts_with("observed-") {
                        return Err(ApiError::not_found(format!(
                            "test_run_wait_observation_unknown: no host-observed run `{run_id}` is available"
                        )));
                    }
                    return Err(ApiError::not_found(format!(
                        "test run `{run_id}` is not indexed"
                    )));
                }
                Err(TestRunWaitValidation::Rejected(error)) => return Err(error),
            };
            inner.test_run_waits.push(wait.clone());
            let revision = self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!("failed to persist the test run wait: {err:#}"))
            })?;
            self.publish_delta_locked(
                &inner,
                DeltaEvent::TestRunWaitCreated {
                    revision,
                    server_instance_id: self.server_instance_id.clone(),
                    wait: wait.clone(),
                },
            );
            (revision, wait)
        };
        // Runs that already settled resume at once, which is also how a
        // session re-fetches a verdict.
        let refresh = self.refresh_test_run_waits();
        self.federation_executor_wake_signal.kick();
        let queued = refresh
            .queue_results
            .get(&wait.id)
            .cloned()
            .unwrap_or_default();
        let notices = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let mut notices = Vec::new();
            for label in &wait.runs {
                if label.remote.is_some() || label.observation.is_some() {
                    continue;
                }
                let Some(registration) = inner.test_run_registrations.get(&label.run_id) else {
                    continue;
                };
                if !engram_verification_record_registration_bound(registration)
                    || registration.declared_native.is_some()
                    || registration.causal_binding.is_some()
                {
                    continue;
                }
                match registration.verification_record.as_ref() {
                    Some(TestRunVerificationAck::Unassociated { reason, .. }) => {
                        notices.push(format!(
                            "Registered test run `{}` is already unassociated (no host check credit): {}. Registration tracks the run, but a direct launcher invocation that unambiguously reports this run's directory is required for host verification credit.",
                            registration.run_id, reason
                        ));
                    }
                    None
                    | Some(
                        TestRunVerificationAck::Received { .. }
                        | TestRunVerificationAck::BindingRetry { .. },
                    ) => {
                        if inner
                            .test_run_observations
                            .index()
                            .artifact_run(&registration.run_id)
                            .next()
                            .is_none()
                            && let Some(reason) =
                                engram_verification_record_unassociable_locked(&inner, registration)
                        {
                            let remedy = inner
                                .find_session_index(&registration.initiating_session_id)
                                .map(|index| {
                                    let session = &inner.sessions[index].session;
                                    engram_unassociated_launch_remedy(
                                        session.agent,
                                        &session.workdir,
                                        &registration.worktree,
                                    )
                                })
                                .unwrap_or_else(|| {
                                    "run `node scripts/test-launcher.mjs ...` directly in the named root without an outer wrapper or conflicting STARTED output".to_owned()
                                });
                            notices.push(format!(
                                "Registered test run `{}` currently has no associated or open direct launcher observation in this worktree ({}). Registration tracks the run and this wait will resume on its outcome, but without an unambiguous direct launcher observation it cannot earn host verification credit; {}.",
                                registration.run_id, reason, remedy
                            ));
                        }
                    }
                    _ => {}
                }
            }
            notices
        };
        Ok(TestRunWaitResponse {
            revision: refresh.revision.unwrap_or(revision),
            wait_id: wait.id.clone(),
            run_ids: wait.run_ids.clone(),
            mode: wait.mode,
            wait,
            resume_prompt_queued: queued.prompt_queued,
            resume_dispatch_requested: queued.dispatch_requested,
            server_instance_id: self.server_instance_id.clone(),
            notices,
        })
    }

    /// One rescan, forced by a registration naming an id not indexed yet,
    /// waited on for at most a second. Rescans are serialized, so it never
    /// commits over a newer scan; if it takes longer it finishes in the
    /// background and the registration proceeds with the index as it is.
    #[cfg(not(test))]
    fn rescan_test_runs_bounded(&self) {
        let state = self.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("termal-test-runs-forced".to_owned())
            .spawn(move || {
                state.refresh_test_runs_from("wait-forced");
                let _ = done_tx.send(());
            });
        if spawned.is_ok() {
            let _ = done_rx.recv_timeout(TEST_RUN_WAIT_FORCED_RESCAN_BOUND);
        }
    }

    #[cfg(test)]
    fn rescan_test_runs_bounded(&self) {}

    /// Resumes and consumes the waits whose runs settled, and consumes those
    /// whose session was removed or became unavailable. Called after every
    /// rescan and after a registration, never before this process's first
    /// full scan (an empty index would read every run as not indexed).
    /// Disk is read without the state lock: failure excerpts, and whether a
    /// run no longer indexed is gone.
    pub(crate) fn refresh_test_run_waits(&self) -> TestRunWaitRefresh {
        self.refresh_test_run_waits_pausing(&|| {})
    }

    /// Boot-recovery replay of an early-boot deferred test-run wait refresh
    /// (`request_recovered_wait_rows`). Cold sessions (`SessionRuntime::None`)
    /// with leading recovered mailbox wakes let the immediately following
    /// `dispatch_orphaned_workflow_prompts()` pass own their first dispatch.
    pub(crate) fn refresh_test_run_waits_for_boot_recovery(&self) -> TestRunWaitRefresh {
        self.refresh_test_run_waits_inner(&|| {}, &|| {}, true, None)
    }

    pub(crate) fn refresh_test_run_waits_for_boot_recovery_session(
        &self,
        session_id: &str,
    ) -> TestRunWaitRefresh {
        self.refresh_test_run_waits_inner(&|| {}, &|| {}, true, Some(session_id))
    }

    /// `refresh_test_run_waits`, calling `after_pick` once the reads are
    /// picked and before they are made: the window in which a scan can
    /// change the index, which a test uses to change it deterministically.
    pub(crate) fn refresh_test_run_waits_pausing(
        &self,
        after_pick: &dyn Fn(),
    ) -> TestRunWaitRefresh {
        self.refresh_test_run_waits_with_hooks(after_pick, &|| {})
    }

    /// Also exposes the completed-read/before-lock window for deterministic
    /// concurrency tests. Production uses no-op hooks through the wrapper.
    pub(crate) fn refresh_test_run_waits_with_hooks(
        &self,
        after_pick: &dyn Fn(),
        after_reads: &dyn Fn(),
    ) -> TestRunWaitRefresh {
        self.refresh_test_run_waits_inner(after_pick, after_reads, false, None)
    }

    fn refresh_test_run_waits_inner(
        &self,
        after_pick: &dyn Fn(),
        after_reads: &dyn Fn(),
        during_boot_recovery: bool,
        session_filter: Option<&str>,
    ) -> TestRunWaitRefresh {
        // Plan bounded reads for every wait phase 2 could satisfy. Missing
        // summaries and pre-handoff registrations may settle off-lock, even
        // when an indexed summary is still nonterminal. This is only an I/O
        // upper bound; phase 2 decides the actual verdicts and consumption.
        let (checks, reads, input_reads) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if inner.test_run_waits.is_empty() {
                return TestRunWaitRefresh::default();
            }
            // The first index scan can finish before post-listen mailbox
            // recovery. Replay the refresh once predecessors have their
            // slots, even if this index never changes again.
            if !inner.boot_queue_predecessors_ready {
                inner.wait_rows.deferred_test_refresh = true;
                return TestRunWaitRefresh::default();
            }
            let mut checks: Vec<(String, TestRunWaitRunLabel)> = Vec::new();
            let mut reads: BTreeMap<String, PathBuf> = BTreeMap::new();
            let mut input_reads: BTreeMap<String, PathBuf> = BTreeMap::new();
            let mut deferred_held_sessions: Vec<String> = Vec::new();
            for wait in &inner.test_run_waits {
                if session_filter.is_some_and(|only| wait.session_id != only) {
                    continue;
                }
                if !inner.boot_queue_predecessors_ready_for_session(&wait.session_id) {
                    deferred_held_sessions.push(wait.session_id.clone());
                    continue;
                }
                // A wait already resumed waits on records only, decided from
                // the host's own record and latest look; it reads no run file.
                if wait
                    .runs
                    .iter()
                    .any(|label| label.registration_progress.record_follow_up)
                {
                    continue;
                }
                let owned_summaries = test_run_wait_summaries(&inner, wait);
                let summaries: Vec<_> = owned_summaries.iter().map(Option::as_ref).collect();
                for (label, summary) in wait.runs.iter().zip(&summaries) {
                    if label.remote.is_some()
                        || label.observation.is_some()
                        || !inner.test_runs.scanned_once
                    {
                        continue;
                    }
                    if summary.is_none()
                        || (label.registration_backed && !label.registration_progress.indexed)
                    {
                        checks.push((wait.id.clone(), label.clone()));
                    }
                }
                let possibly_settled =
                    |(label, summary): (&TestRunWaitRunLabel, &Option<&TestRunSummary>)| {
                        if label.observation.is_some() {
                            return test_run_wait_observation_verdict(&inner, label, false)
                                .is_some();
                        }
                        summary.is_none()
                            || (label.registration_backed && !label.registration_progress.indexed)
                            || test_run_wait_verdict(*summary, false).is_some()
                            || (label.remote.is_none()
                                && test_run_wait_record_final_locked(&inner, label))
                    };
                let mut possibilities = wait.runs.iter().zip(&summaries);
                let possibly_satisfied = match wait.mode {
                    DelegationWaitMode::Any => possibilities.any(possibly_settled),
                    DelegationWaitMode::All => possibilities.all(possibly_settled),
                };
                if !possibly_satisfied {
                    continue;
                }
                input_reads.extend(test_run_wait_input_reads_locked(&inner, &summaries));
                for summary in summaries.into_iter().flatten() {
                    if summary.state == TestRunState::Failed {
                        if let Some(entry) = inner.test_runs.find(&summary.run_id) {
                            reads.insert(summary.run_id.clone(), entry.disk.run_dir.clone());
                        }
                    }
                }
            }
            inner
                .wait_rows
                .deferred_test_refresh_sessions
                .extend(deferred_held_sessions);
            (checks, reads, input_reads)
        };
        after_pick();
        // Each read run's answer, or `None` when its results could not be
        // read: the first resume then decides that run from the host's own
        // state, never holding the wait's other runs back.
        let inputs: HashMap<String, Option<bool>> = input_reads
            .into_iter()
            .map(|(run_id, run_dir)| {
                let committed = test_run_wait_results_have_committed_input(&run_dir);
                (run_id, committed)
            })
            .collect();
        let gone: HashMap<(String, String), TestRunWaitRunGone> = checks
            .iter()
            .filter(|(_, label)| !label.registration_backed || label.registration_progress.indexed)
            .map(|(wait_id, label)| {
                (
                    (wait_id.clone(), label.run_id.clone()),
                    test_run_wait_run_gone(label),
                )
            })
            .filter(|(_, gone)| *gone != TestRunWaitRunGone::Present)
            .collect();
        let registration_observations: HashMap<_, _> = checks
            .into_iter()
            .filter(|(_, label)| label.registration_backed && !label.registration_progress.indexed)
            .map(|(wait_id, label)| {
                let (progress, reason) = test_run_wait_registration_observation(&label);
                (
                    (wait_id, label.run_id),
                    (label.registration_progress, progress, reason),
                )
            })
            .collect();
        let failures: HashMap<String, TestRunCardFailureRead> = reads
            .into_iter()
            .map(|(run_id, run_dir)| {
                let read = test_run_failure_read(&run_dir, TEST_RUN_WAIT_EXCERPT_MAX_BYTES);
                (run_id, read)
            })
            .collect();
        after_reads();
        let mut refresh = TestRunWaitRefresh::default();
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let waits = std::mem::take(&mut inner.test_run_waits);
            let mut remaining = Vec::with_capacity(waits.len());
            let mut consumed: Vec<(TestRunWaitRecord, TestRunWaitConsumedReason)> = Vec::new();
            let mut progress_sessions: Vec<String> = Vec::new();
            let mut progress_changed = false;
            let mut batch_state = WaitRefreshBatchState::new();
            for mut wait in waits {
                if session_filter.is_some_and(|only| wait.session_id != only) {
                    remaining.push(wait);
                    continue;
                }
                if !inner.boot_queue_predecessors_ready_for_session(&wait.session_id) {
                    inner
                        .wait_rows
                        .deferred_test_refresh_sessions
                        .insert(wait.session_id.clone());
                    remaining.push(wait);
                    continue;
                }
                match delegation_wait_parent_eligibility_locked(&inner, &wait.session_id) {
                    DelegationWaitParentEligibility::Eligible => {}
                    DelegationWaitParentEligibility::Missing => {
                        consumed.push((wait, TestRunWaitConsumedReason::SessionRemoved));
                        continue;
                    }
                    DelegationWaitParentEligibility::Unavailable => {
                        consumed.push((wait, TestRunWaitConsumedReason::SessionUnavailable));
                        continue;
                    }
                }
                if wait
                    .runs
                    .iter()
                    .any(|label| label.registration_progress.record_follow_up)
                {
                    if wait_delivery::exclude_reported(&inner, &mut wait) {
                        progress_changed = true;
                        progress_sessions.push(wait.session_id.clone());
                        if !wait
                            .runs
                            .iter()
                            .any(|label| label.registration_progress.record_follow_up)
                        {
                            consumed.push((wait, TestRunWaitConsumedReason::Completed));
                            continue;
                        }
                    }
                    let deferred_before = test_run_wait_deferred_runs(&wait);
                    let follow_up = test_run_wait_record_follow_up_locked(&inner, &mut wait);
                    progress_changed |= test_run_wait_deferred_runs(&wait) > deferred_before;
                    let Some((prompt, reported)) = follow_up else {
                        remaining.push(wait);
                        continue;
                    };
                    let queued = queue_native_wait_resume_in_batch_locked(
                        &mut inner,
                        &wait.session_id,
                        prompt,
                        Source::Records(&wait, &reported),
                        &mut refresh.dispatch_sessions,
                        &mut batch_state,
                        during_boot_recovery,
                    );
                    refresh.queue_results.insert(wait.id.clone(), queued);
                    for label in wait
                        .runs
                        .iter_mut()
                        .filter(|label| reported.iter().any(|(id, _)| id == &label.run_id))
                    {
                        label.registration_progress.record_follow_up = false;
                    }
                    if wait
                        .runs
                        .iter()
                        .any(|label| label.registration_progress.record_follow_up)
                    {
                        // Named the records that reached an outcome; kept
                        // for those still being sent.
                        progress_changed = true;
                        progress_sessions.push(wait.session_id.clone());
                        remaining.push(wait);
                    } else {
                        consumed.push((wait, TestRunWaitConsumedReason::Completed));
                    }
                    continue;
                }
                let owned_summaries = test_run_wait_summaries(&inner, &wait);
                let summaries: Vec<_> = owned_summaries.iter().map(Option::as_ref).collect();
                // A run that left the index since the check above was not
                // checked: not gone yet, so the next refresh checks it. Once
                // the waiting session's project is removed (its sessions
                // stay, without a project), its runs are never indexed again,
                // whatever is on disk.
                let project_removed = inner
                    .find_visible_session_index(&wait.session_id)
                    .and_then(|index| inner.sessions[index].session.project_id.as_deref())
                    .is_none_or(|project_id| inner.find_project(project_id).is_none());
                let mut verdicts = test_run_wait_verdicts(&wait, &summaries, |run_id| {
                    project_removed
                        || gone.contains_key(&(wait.id.clone(), run_id.to_owned()))
                        || wait
                            .runs
                            .iter()
                            .find(|label| label.run_id == run_id)
                            .zip(inner.test_runs.find(run_id))
                            .is_some_and(|(label, entry)| {
                                test_run_wait_identity(label, &entry.disk)
                                    == TestRunWaitIdentity::Differs
                            })
                });
                for (index, label) in wait.runs.iter().enumerate() {
                    if let Some(remote) = &label.remote {
                        verdicts[index] = remote_test_run_wait_verdict(&inner, &wait, remote);
                    } else if label.observation.is_some() {
                        verdicts[index] =
                            test_run_wait_observation_verdict(&inner, label, project_removed);
                    } else if !inner.test_runs.scanned_once {
                        verdicts[index] = None;
                    }
                }
                // A bound run the index dropped because its files could not
                // be read, its directory still there, is unknown for that
                // reason, not as one gone from the index: such a run is not
                // followed for its record (waits/wait_records.rs).
                for (index, label) in wait.runs.iter().enumerate() {
                    if verdicts[index]
                        == Some(TestRunWaitVerdict::Unknown(
                            TestRunCardUnknownReason::NotIndexed,
                        ))
                        && gone.get(&(wait.id.clone(), label.run_id.clone()))
                            == Some(&TestRunWaitRunGone::Unreadable)
                        && test_run_wait_label_registration_locked(&inner, label).is_some()
                    {
                        verdicts[index] = Some(TestRunWaitVerdict::UnknownRegistration(
                            TestRunWaitRegistrationUnknownReason::ArtifactsUnreadable,
                        ));
                    }
                }
                for (index, label) in wait.runs.iter_mut().enumerate() {
                    if !label.registration_backed
                        || label.registration_progress.indexed
                        || project_removed
                    {
                        continue;
                    }
                    // The admitting registration must still be valid at the
                    // first handoff, even if indexing arrived during our reads.
                    let registration_reason = if !inner.test_runs.registered.contains(&label.run_id)
                        || !inner.test_run_registrations.contains_key(&label.run_id)
                    {
                        Some(TestRunWaitRegistrationUnknownReason::RegistrationRetired)
                    } else if !inner
                        .test_run_registrations
                        .get(&label.run_id)
                        .is_some_and(|row| test_run_wait_registration_matches(label, row))
                        || inner.test_runs.find(&label.run_id).is_some_and(|entry| {
                            test_run_wait_identity(label, &entry.disk)
                                == TestRunWaitIdentity::Differs
                        })
                    {
                        Some(TestRunWaitRegistrationUnknownReason::IdentityChanged)
                    } else {
                        None
                    };
                    if let Some(reason) = registration_reason {
                        verdicts[index] = Some(TestRunWaitVerdict::UnknownRegistration(reason));
                        continue;
                    }
                    // Only healthy matching arrival hands off. A request-only
                    // index row must not erase previously observed publication.
                    if summaries[index].is_some()
                        && inner.test_runs.find(&label.run_id).is_some_and(|entry| {
                            entry.disk.results.is_some() && entry.disk.read_failures == 0
                        })
                    {
                        label.registration_progress.indexed = true;
                        label.registration_progress.results_seen = true;
                        label.registration_progress.unreadable_reads = 0;
                        label.registration_progress.generation =
                            label.registration_progress.generation.saturating_add(1);
                        progress_changed = true;
                        continue;
                    }
                    let reason = registration_observations
                        .get(&(wait.id.clone(), label.run_id.clone()))
                        .filter(|(picked, _, _)| *picked == label.registration_progress)
                        .and_then(|(_, progress, reason)| {
                            // Ordering-only no-ops fence old reads in memory
                            // without persisting/publishing a full snapshot.
                            progress_changed |= label.registration_progress.durable_state()
                                != progress.durable_state();
                            label.registration_progress = *progress;
                            *reason
                        });
                    if let Some(reason) = reason {
                        verdicts[index] = Some(TestRunWaitVerdict::UnknownRegistration(reason));
                    }
                }
                // The host's own final record outranks an index that has no
                // verdict for the run: at once for one it reads as unknown, or
                // whose latest read failed. An index that may still answer
                // with the run's terminal results and their diagnostics, for
                // a run it has not listed or still reads as running after a
                // successful read, gets until a full rescan begun after the
                // record became final has completed: it rescans on every tick
                // while a run runs, lists the project's run directories,
                // which hold every registered run, and keeps a run a pending
                // wait names. One gone from disk is settled as not indexed
                // above.
                let mut from_record: HashSet<String> = HashSet::new();
                if inner.test_runs.scanned_once {
                    for (index, label) in wait.runs.iter().enumerate() {
                        if verdicts[index].is_some()
                            || label.remote.is_some()
                            || label.observation.is_some()
                        {
                            continue;
                        }
                        let read_failed =
                            inner.test_runs.find(&label.run_id).is_some_and(|entry| {
                                test_run_wait_identity_matches(label, &entry.disk)
                                    && entry.disk.read_failures > 0
                            });
                        let index_may_answer = summaries[index].is_none_or(|summary| {
                            summary.state == TestRunState::Running && !read_failed
                        });
                        if index_may_answer {
                            // The rescan that completed this generation may
                            // have begun before the record became final; the
                            // next one began after it.
                            let final_at = inner
                                .test_run_record_final_at_scan
                                .get(&label.run_id)
                                .copied()
                                .unwrap_or(0);
                            if inner.test_run_scan_generation < final_at.saturating_add(2) {
                                continue;
                            }
                        }
                        if let Some(verdict) =
                            test_run_wait_record_verdict_locked(&inner, label, summaries[index])
                        {
                            verdicts[index] = Some(verdict);
                            from_record.insert(label.run_id.clone());
                        }
                    }
                }
                if !test_run_wait_satisfied(&wait, &verdicts) {
                    remaining.push(wait);
                    continue;
                }
                // A run that failed after the reads were picked has no read
                // yet: the next refresh reads it, rather than resuming
                // without diagnostics that are there. A read that was made is
                // an answer, even one that found nothing, and even one that
                // could not read results.json whole (Unavailable: a
                // replacement race, or a file over the 1 MiB read limit).
                // Waiting on those could defer the resume for good, so the
                // prompt says the diagnostics are not available here instead.
                let unread_failure = wait.run_ids.iter().zip(&verdicts).any(|(run_id, verdict)| {
                    *verdict == Some(TestRunWaitVerdict::Fail)
                        && wait
                            .runs
                            .iter()
                            .find(|label| &label.run_id == run_id)
                            .is_some_and(|label| {
                                label.remote.is_none() && label.observation.is_none()
                            })
                        && !failures.contains_key(run_id)
                        // A verdict the host's record gave has no failure read:
                        // the index has no failed results to read it from.
                        && !from_record.contains(run_id)
                });
                if unread_failure {
                    remaining.push(wait);
                    continue;
                }
                // Use the identity-matching index observation, never a fresh
                // read of a possibly replaced run directory under this lock.
                let evidence = wait
                    .runs
                    .iter()
                    .filter_map(|label| {
                        if label.observation.is_some() {
                            return None;
                        }
                        let entry = inner.test_runs.find(&label.run_id)?;
                        if !test_run_wait_identity_matches(label, &entry.disk)
                            || entry.disk.read_failures > 0
                        {
                            return None;
                        }
                        Some((
                            label.run_id.clone(),
                            entry.disk.results.as_ref()?.wait_evidence.clone(),
                        ))
                    })
                    .collect();
                // A run that settled after the reads were picked has no
                // committed-input read yet: the next refresh reads it, as it
                // does an unread failure.
                let deferred_before = test_run_wait_deferred_runs(&wait);
                let Some((records, follow_up)) = test_run_wait_first_resume_records_locked(
                    &mut inner, &mut wait, &verdicts, &inputs,
                ) else {
                    // Its one deferral is kept across a restart.
                    progress_changed |= test_run_wait_deferred_runs(&wait) > deferred_before;
                    remaining.push(wait);
                    continue;
                };
                let prompt = build_test_run_wait_prompt(
                    &wait, &summaries, &verdicts, &failures, &evidence, &records,
                );
                let queued = queue_native_wait_resume_in_batch_locked(
                    &mut inner,
                    &wait.session_id,
                    prompt,
                    Source::Verdicts(&wait, &verdicts),
                    &mut refresh.dispatch_sessions,
                    &mut batch_state,
                    during_boot_recovery,
                );
                refresh.queue_results.insert(wait.id.clone(), queued);
                if follow_up {
                    // Resumed, and kept for the later resumes its marks ask.
                    progress_changed = true;
                    progress_sessions.push(wait.session_id.clone());
                    remaining.push(wait);
                } else {
                    consumed.push((wait, TestRunWaitConsumedReason::Completed));
                }
            }
            batch_state.finish(&mut inner);
            *inner.test_run_waits = remaining;
            if !consumed.is_empty() {
                // A run no wait names any longer can become compaction-eligible.
                inner.test_runs.compaction_examined_revision = None;
            }
            if consumed.is_empty() && !progress_changed {
                return refresh;
            }
            match self.commit_locked(&mut inner) {
                Ok(revision) => {
                    for (wait, reason) in &consumed {
                        self.publish_test_run_waits_consumed(
                            &inner,
                            revision,
                            std::slice::from_ref(wait),
                            *reason,
                        );
                    }
                    if !progress_sessions.is_empty() {
                        self.publish_session_waits_for_sessions_locked(&inner, progress_sessions);
                    }
                    refresh.revision = Some(revision);
                }
                Err(err) => {
                    // Progress, queued prompts and removals stay in memory and
                    // reach disk with the next commit; clients resync on the gap.
                    eprintln!("test run wait> failed to record wait refresh: {err:#}");
                    refresh.revision = Some(inner.revision);
                }
            }
        }
        if let Some(revision) = refresh.revision {
            #[cfg(test)]
            if let Some(hook) =
                TEST_BEFORE_TEST_RUN_WAIT_DISPATCH.with(|slot| slot.borrow_mut().take())
            {
                hook();
            }
            self.dispatch_delegation_wait_resumes(
                revision,
                std::mem::take(&mut refresh.dispatch_sessions),
            );
        }
        refresh
    }
}

/// What a refresh did: the revision of its progress/consumption commit,
/// the queue result per resumed wait, and the sessions to dispatch.
#[derive(Default)]
pub(crate) struct TestRunWaitRefresh {
    pub(crate) revision: Option<u64>,
    queue_results: BTreeMap<String, DelegationWaitQueueResult>,
    dispatch_sessions: Vec<(String, String)>,
}

fn normalize_test_run_wait_ids(ids: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut normalized = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(id) = non_empty_trimmed(&id) else {
            return Err(ApiError::bad_request("test run ids cannot be empty"));
        };
        remote_test_run_reference(&id)?;
        // Distinct ids, as for delegation waits: a repeat is dropped.
        if !normalized.contains(&id) {
            normalized.push(id);
        }
    }
    if normalized.is_empty() || normalized.len() > MAX_TEST_RUN_WAIT_RUNS {
        return Err(ApiError::bad_request(format!(
            "a test run wait names 1 to {MAX_TEST_RUN_WAIT_RUNS} runs"
        )));
    }
    Ok(normalized)
}
