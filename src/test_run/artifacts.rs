// Provider-to-launcher artifact association beside observations.rs.
// Owns bounded validation of the original tool's explicit locator, retention
// of exactly associated terminal facts, and launch-only uncertainty projection.
// Provider lifecycle monitoring stays in observations.rs. Does not
// guess by PID/time/command similarity, scan processes, mint verification or
// final host proof, or manufacture a launcher registration ACK.

use crate::claude::EngramObservationProvenance;
#[cfg(test)]
use crate::codex::record_codex_terminal_observation_visit;
use crate::engram::check::{
    EngramCheckCommand, engram_dart_worktree_matches, engram_focused_launcher, engram_network_path,
    engram_observed_focused_launch,
};
use crate::engram::host_adapter::sha256_hex;
use crate::engram::turn_checks::ENGRAM_CARRIED_LAUNCH_SLACK_SECONDS;
use crate::engram::turn_checks::EngramHost;
use crate::state::{AppState, StateInner};
use crate::test_run::native_completion::{
    TestRunNativeCompletionFact, TestRunNativeCompletionPhase, TestRunNativeCompletionRefusal,
    TestRunNativeCompletionRefusalCode, test_run_native_completion_from_settlement,
};
use crate::test_run::observations::{
    LauncherOutputOwner, TestRunCommandObservation, TestRunObservedArtifact,
    collect_observation_compaction_projects_locked, test_run_observation_matches_run,
    test_run_runtime_identity,
};
use crate::test_run::{
    TEST_RUN_PATH_MAX_BYTES, TestRunDisk, test_run_display_path, test_run_matching_registration,
    test_run_path_key,
};
use crate::test_run::{TestRunPreset, TestRunState, TestRunUnknownReason};
use anyhow::Result;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_TEST_RUN_TERMINAL_RETENTION_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_TEST_RUN_TERMINAL_RETENTION_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Replay-only artifact-association override derived from the original
/// uncompacted Codex terminal before lossy compaction strips `RUN`/`STARTED`
/// or duplicate/overridden `results:` lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexArtifactReplayOverride {
    /// Run the normal post-locator disk, ownership, interval, and snapshot
    /// validation on the exact `(directory, run_id)` parsed from the original
    /// uncompacted output without re-scanning compacted text.
    Associate { directory: PathBuf, run_id: String },
    /// Persist the exact refusal computed from the original uncompacted output
    /// without re-scanning compacted text for a surviving `results:` locator.
    Refuse(TestRunNativeCompletionRefusal),
    /// Suppress artifact association from compacted text without synthesizing
    /// a refusal (no explicit locator in original output, or fail-closed on
    /// compaction overflow).
    Suppress,
}

struct CodexScopedArtifactReplayContext {
    session_id: String,
    provenance: EngramObservationProvenance,
    key: String,
    command: String,
    action: CodexArtifactReplayOverride,
}

thread_local! {
    static CODEX_SCOPED_ARTIFACT_REPLAY_OVERRIDE: std::cell::RefCell<Option<CodexScopedArtifactReplayContext>> =
        const { std::cell::RefCell::new(None) };
}

/// Synchronous, one-shot RAII guard scoping a compacted replay artifact
/// override to a single `CurrentGeneration` recorder call on this thread.
/// Restores any prior context unconditionally on `Drop` without holding any
/// shared state lock.
pub(crate) struct CodexScopedArtifactReplayGuard {
    previous: Option<CodexScopedArtifactReplayContext>,
}

impl Drop for CodexScopedArtifactReplayGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CODEX_SCOPED_ARTIFACT_REPLAY_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = previous;
        });
    }
}

pub(crate) fn scope_codex_artifact_replay_override(
    session_id: &str,
    provenance: &EngramObservationProvenance,
    key: &str,
    command: &str,
    action: CodexArtifactReplayOverride,
) -> CodexScopedArtifactReplayGuard {
    let context = CodexScopedArtifactReplayContext {
        session_id: session_id.to_owned(),
        provenance: provenance.clone(),
        key: key.to_owned(),
        command: command.to_owned(),
        action,
    };
    let previous =
        CODEX_SCOPED_ARTIFACT_REPLAY_OVERRIDE.with(|cell| cell.borrow_mut().replace(context));
    CodexScopedArtifactReplayGuard { previous }
}

fn take_scoped_codex_artifact_replay_override(
    session_id: &str,
    provenance: &EngramObservationProvenance,
    key: &str,
    command: &str,
) -> Option<CodexArtifactReplayOverride> {
    CODEX_SCOPED_ARTIFACT_REPLAY_OVERRIDE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let matches = slot.as_ref().is_some_and(|ctx| {
            ctx.session_id == session_id
                && ctx.provenance == *provenance
                && ctx.key == key
                && ctx.command == command
        });
        if matches {
            slot.take().map(|ctx| ctx.action)
        } else {
            None
        }
    })
}

/// Pure locator parser shared by live `validate_test_command_artifact` and
/// lossy deferred-terminal compaction. Preserves exact live validation order
/// and refusal facts (`ArtifactLocatorInvalid`, `ArtifactLocatorAmbiguous`,
/// `ArtifactRunIdInvalid`).
pub(crate) fn classify_test_command_artifact_locator(
    output: &str,
) -> Result<Option<(PathBuf, String)>, TestRunNativeCompletionRefusal> {
    use TestRunNativeCompletionFact::*;
    use TestRunNativeCompletionRefusalCode::*;
    let mut locators = BTreeSet::new();
    for line in output.lines() {
        let line = line.trim();
        let directory = if let Some(directory) = line
            .strip_prefix("RUN ")
            .or_else(|| line.strip_prefix("STARTED "))
        {
            PathBuf::from(directory)
        } else if let Some(results) = line.strip_prefix("results: ") {
            let path = FsPath::new(results);
            if path.file_name().and_then(|name| name.to_str()) != Some("results.json") {
                continue;
            }
            let Some(directory) = path.parent() else {
                continue;
            };
            directory.to_path_buf()
        } else {
            continue;
        };
        if !directory.is_absolute()
            || directory.to_string_lossy().len() > TEST_RUN_PATH_MAX_BYTES
            || engram_network_path(&directory.to_string_lossy())
        {
            return Err(TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::ArtifactAssociation,
                ArtifactLocatorInvalid,
                &[
                    (LocatorAbsolute, directory.is_absolute()),
                    (
                        LocatorWithinBound,
                        directory.to_string_lossy().len() <= TEST_RUN_PATH_MAX_BYTES,
                    ),
                    (
                        LocatorLocal,
                        !engram_network_path(&directory.to_string_lossy()),
                    ),
                ],
            ));
        }
        locators.insert(directory);
        if locators.len() > 1 {
            return Err(TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::ArtifactAssociation,
                ArtifactLocatorAmbiguous,
                &[(SingleLocator, false)],
            ));
        }
    }
    let Some(directory) = locators.into_iter().next() else {
        return Ok(None);
    };
    let Some(run_id) = directory.file_name().and_then(|name| name.to_str()) else {
        return Err(TestRunNativeCompletionRefusal::new(
            TestRunNativeCompletionPhase::ArtifactAssociation,
            ArtifactRunIdInvalid,
            &[(RunIdValid, false)],
        ));
    };
    if !is_canonical_test_run_id(run_id) {
        return Err(TestRunNativeCompletionRefusal::new(
            TestRunNativeCompletionPhase::ArtifactAssociation,
            ArtifactRunIdInvalid,
            &[(RunIdValid, false)],
        ));
    }
    let run_id = run_id.to_owned();
    Ok(Some((directory, run_id)))
}

pub(crate) fn test_run_observation_launch_unconfirmed(row: &mut TestRunCommandObservation) {
    row.summary.state = TestRunState::Unknown;
    row.summary.unknown_reason = Some(TestRunUnknownReason::ResultsUnreadable);
    row.summary.error = Some("Launcher result describes only the launch; the test run's terminal outcome is not confirmed.".to_owned());
    row.summary.exit_code = None;
}

fn test_run_artifact_observation_matches_snapshot(
    actual: &TestRunCommandObservation,
    expected: &TestRunCommandObservation,
) -> bool {
    let mut identity = actual.clone();
    identity.native_completion_refusal = expected.native_completion_refusal.clone();
    &identity == expected
}

pub(crate) fn is_canonical_test_run_id(name: &str) -> bool {
    name.strip_prefix("test-")
        .and_then(|id| Uuid::parse_str(id).ok())
        .is_some_and(|id| name == format!("test-{id}"))
}

impl AppState {
    pub(crate) fn retain_test_command_artifact_refusal(
        &self,
        expected: &TestRunCommandObservation,
        code: TestRunNativeCompletionRefusalCode,
        facts: &[(TestRunNativeCompletionFact, bool)],
    ) {
        self.retain_test_command_artifact_refusal_record(
            expected,
            TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::ArtifactAssociation,
                code,
                facts,
            ),
        );
    }

    fn retain_test_command_artifact_refusal_record(
        &self,
        expected: &TestRunCommandObservation,
        refusal: TestRunNativeCompletionRefusal,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(current) = inner.test_run_observations.get(&expected.execution_id) else {
            return;
        };
        // An off-lock callback cannot rewrite a newer row or an established
        // association, including the exact image held by a receipt's fence.
        if current.artifact.is_some()
            || !test_run_artifact_observation_matches_snapshot(current, expected)
        {
            return;
        }
        if current.native_completion_refusal.as_ref() == Some(&refusal) {
            return;
        }
        let Some(updated) = inner
            .test_run_observations
            .update(&expected.execution_id, |row| {
                row.native_completion_refusal = Some(refusal);
                row.clone()
            })
        else {
            return;
        };
        self.persist_test_command_observation_locked(&mut inner, updated);
    }

    // Retain factual terminal results before artifacts can disappear. Use the
    // same positive association as API/SSE alias suppression, with no I/O or
    // evidence settlement here. A native terminal proof is never rewritten.
    #[cfg(test)]
    pub(crate) fn retain_test_command_artifact_terminals_locked(&self, inner: &mut StateInner) {
        self.retain_test_command_artifact_terminals_with_projects_locked(inner, None);
    }

    pub(crate) fn retain_test_command_artifact_terminals_for_projects_locked(
        &self,
        inner: &mut StateInner,
        affected_projects: &mut HashSet<Option<String>>,
    ) {
        self.retain_test_command_artifact_terminals_with_projects_locked(
            inner,
            Some(affected_projects),
        );
    }

    fn retain_test_command_artifact_terminals_with_projects_locked(
        &self,
        inner: &mut StateInner,
        affected_projects: Option<&mut HashSet<Option<String>>>,
    ) {
        // Use maintained row indexes and preserve the entry vector order.
        // The same exact predicates still decide each candidate's outcome.
        let observations = &inner.test_run_observations;
        let entries = &inner.test_runs.entries;
        let pending = observations
            .index()
            .unfinished_artifact_runs()
            .chain(inner.test_run_registrations.index().pending_native_runs())
            .chain(inner.test_run_registrations.index().pending_plain_runs());
        let keys = pending
            .flat_map(|run| entries.keys_for_run_id(run))
            .collect::<BTreeSet<_>>();
        let mut terminal = Vec::new();
        let mut native_outcomes = Vec::new();
        let mut writer_updates = Vec::new();
        for key in keys {
            let Some(entry) = entries.get_by_key(key) else {
                continue;
            };
            #[cfg(test)]
            TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.set(count.get() + 1));
            let run_id = &entry.summary.run_id;
            let disk = &entry.disk;
            // A legacy request can reappear before the results. The exact
            // request alone resolves mode, never completion of a writer.
            if disk.run_id == *run_id
                && disk.request_read
                && let Some(row) = inner.test_run_registrations.get(run_id)
                && row.run_id == *run_id
                && row.pending_plain_writer.root().is_some()
                && disk.worktree == row.worktree
                && disk.detached == Some(true)
                && disk.preset == TestRunPreset::Focused
                && let Some(next) = row.pending_plain_writer.after_read(
                    disk.plain_worker,
                    disk.is_clean_terminal()
                        && disk
                            .results
                            .as_ref()
                            .is_some_and(|r| r.plain_worker_finished),
                )
                && test_run_matching_registration(inner, disk).is_some()
            {
                writer_updates.push((run_id.clone(), next));
            }
            if entry.disk.run_id != *run_id
                || !entry.disk.is_terminal()
                || !matches!(
                    entry.summary.state,
                    TestRunState::Passed | TestRunState::Failed
                )
            {
                continue;
            }
            // An exact existing run id is enough to diagnose a refusal, never
            // enough to retain completion. The helper still applies every
            // original registration/provider/artifact predicate below.
            if let Some(registration) = inner
                .test_run_registrations
                .get(run_id)
                .filter(|row| row.run_id == *run_id && row.native_completion.is_none())
            {
                let mut completion = None;
                let mut refusal = None;
                // Native completion may need an already-ended provider row.
                // Keep its exact bucket even after the ordinary observation settles.
                for row in observations
                    .index()
                    .artifact_run(run_id)
                    .filter(|key| registration.permits_execution(key))
                    .filter_map(|key| observations.get(key))
                {
                    match test_run_native_completion_from_settlement(
                        inner,
                        registration,
                        Some(row),
                        entry,
                    ) {
                        Ok(candidate) if completion.is_none() => completion = Some(candidate),
                        Ok(_) => {
                            // Preserve original ambiguity semantics: only
                            // qualifying provider executions count here.
                            completion = None;
                            refusal = Some(TestRunNativeCompletionRefusal::new(
                                TestRunNativeCompletionPhase::NativeCompletion,
                                TestRunNativeCompletionRefusalCode::ProviderExecutionAmbiguous,
                                &[(TestRunNativeCompletionFact::SingleProviderExecution, false)],
                            ));
                            break;
                        }
                        Err(reason) if refusal.is_none() => refusal = Some(reason),
                        Err(_) => {}
                    }
                }
                if completion.is_some() {
                    refusal = None;
                }
                if completion.is_none() && refusal.is_none() {
                    refusal = test_run_native_completion_from_settlement(
                        inner,
                        registration,
                        None,
                        entry,
                    )
                    .err();
                }
                native_outcomes.push((run_id.clone(), completion, refusal));
            }
            let Some(digest) = entry
                .summary
                .detail_version
                .as_deref()
                .and_then(|version| version.strip_prefix("sha256:"))
            else {
                continue;
            };
            for row in observations
                .index()
                .unfinished_artifact_rows(run_id)
                .filter_map(|key| observations.get(key))
                .filter(|row| {
                    #[cfg(test)]
                    TEST_TEST_RUN_TERMINAL_RETENTION_ROWS.with(|count| count.set(count.get() + 1));
                    row.summary.ended_at.is_none()
                })
            {
                #[cfg(test)]
                TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.set(count.get() + 1));
                if test_run_observation_matches_run(inner, &entry.summary, Some(&entry.disk), row) {
                    terminal.push((
                        row.execution_id.clone(),
                        entry.summary.clone(),
                        digest.to_owned(),
                    ));
                }
            }
        }
        let mut registration_changed = !writer_updates.is_empty();
        for (run, next) in writer_updates {
            if next.root().is_none() {
                inner.note_settling_plain_worker(&run);
            }
            inner
                .test_run_registrations
                .update(&run, |row| row.pending_plain_writer = next);
        }
        let mut native_completed = false;
        for (run_id, completion, refusal) in native_outcomes {
            if inner.test_run_registrations.get(&run_id).is_none_or(|row| {
                row.native_completion.is_some()
                    || row.native_completion_refusal == refusal && completion.is_none()
            }) {
                continue;
            }
            registration_changed = true;
            inner.test_run_registrations.update(&run_id, |row| {
                if row.native_completion.is_none() {
                    row.native_completion = completion;
                    row.native_completion_refusal = refusal;
                    if row.native_completion.is_some() {
                        self.queue_causal_test_completion_notification(row);
                        native_completed = true;
                    }
                }
            });
        }
        let mut retained_rows = Vec::with_capacity(terminal.len());
        let mut retained_ids = Vec::with_capacity(terminal.len());
        for (id, terminal, digest) in terminal {
            let Some(row) = inner.test_run_observations.update(&id, |row| {
                // Keep original execution identity, provenance and authority.
                // The result digest fences later artifact replacement
                // independently of the request match that established it.
                if let Some(artifact) = &mut row.artifact {
                    artifact.terminal_digest = Some(digest);
                }
                row.summary.state = terminal.state;
                row.summary.ended_at = terminal.ended_at;
                row.summary.exit_code = terminal.exit_code;
                row.summary.interrupted = terminal.interrupted;
                row.summary.unknown_reason = terminal.unknown_reason;
                row.summary.error = terminal.error;
                row.summary.current_stage = terminal.current_stage;
                row.summary.stages = terminal.stages;
                row.summary.detail_version = terminal.detail_version;
                row.clone()
            }) else {
                continue;
            };
            retained_ids.push(row.execution_id.clone());
            retained_rows.push(row);
        }
        let observation_changed = !retained_rows.is_empty();
        if observation_changed {
            if let Some(projects) = affected_projects {
                self.persist_test_run_evidence_batch_scoped_compaction_locked(inner, retained_rows);
                for id in &retained_ids {
                    if let Some(row) = inner.test_run_observations.get(id) {
                        collect_observation_compaction_projects_locked(inner, row, projects);
                    }
                }
            } else {
                self.persist_test_run_evidence_batch_locked(inner, retained_rows, Vec::new());
            }
        }
        if registration_changed && !observation_changed {
            // A foreground provider may already have persisted its terminal.
            // Remote publication still requires exact durable read-back of
            // this registration and its original observation.
            if let Err(error) = self.persist_internal_locked(inner) {
                eprintln!("test run terminal persistence deferred: {error:#}");
            }
        }
        if native_completed {
            // Diagnostic-only updates keep their existing persistence path.
            // Publication still requires exact durable original custody.
            self.federation_executor_wake_signal.kick();
        }
    }

    pub(crate) fn observe_test_command_artifact(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        line: &str,
        output: &str,
        output_cut: bool,
    ) {
        if !output_cut {
            self.validate_test_command_artifact(session_id, provenance, key, line, output, None);
        }
    }

    /// Explicit replay-override entry point for late-end settlement. Routes
    /// through the single shared `validate_test_command_artifact_inner`
    /// pipeline so `Associate`, `Refuse`, and `Suppress` preserve all normal
    /// row-selection, `declared_native`, disk, ownership, interval, and
    /// snapshot guards without re-parsing compacted output.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observe_test_command_artifact_with_override(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        line: &str,
        output: &str,
        output_cut: bool,
        expected_execution_id: Option<&str>,
        replay_override: Option<&CodexArtifactReplayOverride>,
    ) {
        if !output_cut {
            self.validate_test_command_artifact_inner(
                session_id,
                provenance,
                key,
                line,
                output,
                None,
                expected_execution_id,
                replay_override.cloned(),
            );
        }
    }

    fn select_test_command_artifact_row(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        line: &str,
        expected_execution_id: Option<&str>,
    ) -> Option<(
        EngramCheckCommand,
        TestRunCommandObservation,
        Option<LauncherOutputOwner>,
        bool,
    )> {
        let command = EngramHost::recognized_check(line)
            .or_else(|| engram_observed_focused_launch(line, provenance))
            .filter(|command| {
                command.simple && EngramHost::launcher_arguments(command).is_some()
            })?;
        let fingerprint = EngramHost::check_fingerprint(&command);
        let tool_identity = sha256_hex(key.as_bytes());
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session_id)?;
        let runtime_identity = test_run_runtime_identity(&inner.sessions[index], provenance);
        let bucket = (
            Some(session_id.to_owned()),
            runtime_identity.clone(),
            tool_identity.clone(),
        );
        let mut rows = inner
            .test_run_observations
            .index()
            .runtime_tool(&bucket)
            .filter_map(|id| inner.test_run_observations.get(id))
            .inspect(|_| {
                #[cfg(test)]
                record_codex_terminal_observation_visit();
            })
            .filter(|row| {
                row.summary.owner_session_id.as_deref() == Some(session_id)
                    && row.runtime_identity == runtime_identity
                    && row.runtime_identity.is_some()
                    && !matches!(
                        provenance,
                        EngramObservationProvenance::Runtime { turn_generation, .. }
                            if row.turn_generation != *turn_generation
                    )
                    && row.tool_identity == tool_identity
                    && row.command_fingerprint == fingerprint
                    && (matches!(provenance, EngramObservationProvenance::Runtime { .. })
                        || inner.sessions[index]
                            .pending_launcher_outputs
                            .get(&row.execution_id)
                            .map(|output| output.owner)
                            != Some(LauncherOutputOwner::CodexItem))
            });
        let row = rows.next().cloned()?;
        if rows.next().is_some() {
            return None;
        }
        if expected_execution_id.is_some_and(|expected| row.execution_id != expected) {
            return None;
        }
        let owner = inner.sessions[index]
            .pending_launcher_outputs
            .get(&row.execution_id)
            .map(|output| output.owner);
        Some((
            command,
            row,
            owner,
            inner.sessions[index].session.agent == crate::wire::Agent::Gemini,
        ))
    }

    /// A complete Codex RUN can distinguish two open launches before POST.
    /// Use the same locator validation but leave durable association and any
    /// refusal to the original terminal output.
    pub(crate) fn validate_test_command_artifact(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        line: &str,
        output: &str,
        provisional: Option<(&str, &mut Option<Arc<TestRunObservedArtifact>>)>,
    ) {
        self.validate_test_command_artifact_inner(
            session_id,
            provenance,
            key,
            line,
            output,
            provisional,
            None,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_test_command_artifact_inner(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        line: &str,
        output: &str,
        provisional: Option<(&str, &mut Option<Arc<TestRunObservedArtifact>>)>,
        expected_execution_id: Option<&str>,
        explicit_override: Option<CodexArtifactReplayOverride>,
    ) {
        let active_override = if explicit_override.is_some() {
            explicit_override
        } else if provisional.is_none() {
            take_scoped_codex_artifact_replay_override(session_id, provenance, key, line)
        } else {
            None
        };
        let Some((command, row, output_owner, gemini)) = self.select_test_command_artifact_row(
            session_id,
            provenance,
            key,
            line,
            expected_execution_id,
        ) else {
            return;
        };
        // Native runs already own their original reservation and artifact.
        // Console locators, previews and persisted-output metadata cannot
        // replace that association.
        if row.declared_native.is_some() {
            return;
        }
        use TestRunNativeCompletionFact::*;
        use TestRunNativeCompletionRefusalCode::*;
        let refuse = |code, facts: &[_]| {
            if provisional.is_none() {
                self.retain_test_command_artifact_refusal(&row, code, facts);
            }
        };
        let (directory, run_id) = match active_override {
            Some(CodexArtifactReplayOverride::Associate { directory, run_id }) => {
                (directory, run_id)
            }
            Some(CodexArtifactReplayOverride::Refuse(refusal)) => {
                if provisional.is_none() {
                    self.retain_test_command_artifact_refusal_record(&row, refusal);
                }
                return;
            }
            Some(CodexArtifactReplayOverride::Suppress) => return,
            None => match classify_test_command_artifact_locator(output) {
                Ok(Some((directory, run_id))) => (directory, run_id),
                Ok(None) => {
                    // No explicit locator was offered for association. In particular,
                    // a non-locator frame cannot rewrite an original observation.
                    return;
                }
                Err(refusal) => {
                    if provisional.is_none() {
                        self.retain_test_command_artifact_refusal_record(&row, refusal);
                    }
                    return;
                }
            },
        };
        let run_id = run_id.as_str();
        // All filesystem work remains off the global lock. A copied or linked
        // foreign directory cannot substitute for this worktree's exact run.
        if row.summary.worktree.is_empty() {
            refuse(ArtifactWorktreeUnavailable, &[(WorktreePresent, false)]);
            return;
        }
        let Some(expected_parent) =
            EngramHost::run_artifact_directory(FsPath::new(&row.summary.worktree))
        else {
            refuse(ArtifactRootUnavailable, &[(ArtifactRootAvailable, false)]);
            return;
        };
        let Ok(expected_parent) = fs::canonicalize(expected_parent) else {
            refuse(ArtifactRootUnavailable, &[(ArtifactRootResolved, false)]);
            return;
        };
        let Ok(canonical) = fs::canonicalize(&directory) else {
            refuse(ArtifactDirectoryUnavailable, &[(DirectoryResolved, false)]);
            return;
        };
        if canonical != expected_parent.join(run_id) {
            refuse(ArtifactDirectoryMismatch, &[(DirectoryMatches, false)]);
            return;
        }
        let launch = engram_focused_launcher(&command.program, &command.argv[1..])
            .and_then(Result::ok)
            .filter(|launch| launch.detached || gemini);
        let (started, request_identity) = if provisional.is_some() {
            // A RUN can precede registration and results. Only read the bounded
            // request, with no file digest or history projection. The POST
            // rechecks this same immutable registration identity under lock.
            let Some(launch) = launch.as_ref().filter(|launch| launch.detached) else {
                return;
            };
            let Ok((bytes, _)) = crate::host_reads::bounded_file_read::read_bounded_file_versioned(
                &canonical.join("request.json"),
                crate::test_run::TEST_RUN_JSON_MAX_BYTES,
            ) else {
                return;
            };
            let Ok(request) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                return;
            };
            let Some(root) = request["root"].as_str() else {
                return;
            };
            if request["runId"].as_str() != Some(run_id)
                || request["owner"].as_str() != Some(session_id)
                || !engram_dart_worktree_matches(
                    FsPath::new(&row.summary.worktree),
                    FsPath::new(root),
                )
                || request["full"].as_bool() != Some(false)
                || !request["liveEngram"].is_null()
                || !request["scope"].is_null()
                || request["detached"].as_bool() != Some(true)
                || request["input"].as_str() != Some("commit")
                || launch.input.is_some_and(|v| v != "commit")
                || !TestRunDisk::focused_request_matches(&request, launch.inner)
            {
                return;
            }
            let Ok(identity) = crate::test_run::test_run_registration_identity(&request) else {
                return;
            };
            (
                request["started"].as_str().map(str::to_owned),
                Some(identity),
            )
        } else {
            let Some(disk) = TestRunDisk::read(&canonical, None) else {
                refuse(ArtifactRequestUnavailable, &[(RequestReadable, false)]);
                return;
            };
            let worktree_matches = if launch.is_some() {
                engram_dart_worktree_matches(
                    FsPath::new(&row.summary.worktree),
                    FsPath::new(&disk.worktree),
                )
            } else {
                test_run_path_key(&disk.worktree) == test_run_path_key(&row.summary.worktree)
            };
            if disk.run_id != run_id
                || disk.owner.as_deref() != Some(session_id)
                || !worktree_matches
                || disk.request_identity.is_none()
            {
                refuse(
                    ArtifactRequestMismatch,
                    &[
                        (RunMatches, disk.run_id == run_id),
                        (
                            RequestOwnerMatches,
                            disk.owner.as_deref() == Some(session_id),
                        ),
                        (WorktreeMatches, worktree_matches),
                        (RequestIdentityPresent, disk.request_identity.is_some()),
                    ],
                );
                return;
            }
            let mode =
                EngramHost::launcher_arguments(&command).and_then(|words| words.get(2).cloned());
            if (disk.preset == TestRunPreset::Full) != (mode.as_deref() == Some("full")) {
                refuse(ArtifactModeMismatch, &[(ModeMatches, false)]);
                return;
            }
            // A Gemini terminal delta can name a different run by the same owner
            // in this checkout. Check its foreground request as well as detached
            // launches. Automatic input selection can produce either input kind.
            if let Some(launch) = launch
                && (disk.preset != TestRunPreset::Focused
                    || disk.detached != Some(launch.detached)
                    || (launch.detached && !disk.committed_input)
                    || launch
                        .input
                        .is_some_and(|kind| (kind == "commit") != disk.committed_input)
                    || !disk.matches_focused_argv(launch.inner))
            {
                refuse(ArtifactRequestMismatch, &[(ObservationMatches, false)]);
                return;
            }
            (disk.started_at, disk.request_identity)
        };
        // The locator is explicit; this interval is only an anti-replay guard,
        // never a way of choosing a nearby run from a directory scan.
        let Some(observed) = row
            .summary
            .started_at
            .as_deref()
            .and_then(EngramHost::check_timestamp)
        else {
            refuse(
                ArtifactObservationTimeUnavailable,
                &[(ObservationTimeAvailable, false)],
            );
            return;
        };
        let Some(requested) = started.as_deref().and_then(EngramHost::check_timestamp) else {
            refuse(
                ArtifactRequestTimeUnavailable,
                &[(RequestTimeAvailable, false)],
            );
            return;
        };
        let Some(floor) = observed.checked_sub_signed(chrono::TimeDelta::seconds(
            ENGRAM_CARRIED_LAUNCH_SLACK_SECONDS,
        )) else {
            refuse(ArtifactLaunchWindowInvalid, &[(TimeFloorAvailable, false)]);
            return;
        };
        if requested < floor || requested > chrono::Utc::now() {
            refuse(ArtifactLaunchWindowInvalid, &[(WithinLaunchWindow, false)]);
            return;
        }
        let artifact = TestRunObservedArtifact {
            run_id: run_id.to_owned(),
            run_directory: test_run_display_path(&canonical),
            request_identity,
            terminal_digest: None,
        };
        if let Some((execution, capture)) = provisional {
            if row.execution_id != execution || output_owner != Some(LauncherOutputOwner::CodexItem)
            {
                return;
            }
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            if !matches!(provenance, EngramObservationProvenance::Runtime { token, turn_generation }
                if inner.sessions[index].runtime.matches_runtime_token(token) && *turn_generation == row.turn_generation)
                || !inner
                    .test_run_observations
                    .get(execution)
                    .is_some_and(|current| {
                        test_run_artifact_observation_matches_snapshot(current, &row)
                    })
            {
                return;
            }
            if let Some(pending) = inner.sessions[index]
                .pending_launcher_outputs
                .get_mut(execution)
                && pending.owner == LauncherOutputOwner::CodexItem
            {
                let proof = Arc::new(artifact);
                pending.provisional_run = Arc::downgrade(&proof);
                *capture = Some(proof);
            }
            return;
        }
        if self.attach_validated_command_artifact(
            session_id,
            provenance,
            row,
            output_owner,
            artifact,
        ) {
            // Reuse the existing artifact reader/index, including for a background reply.
            self.refresh_test_runs_from("command-artifact");
        }
    }

    pub(crate) fn attach_validated_command_artifact(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        mut snapshot: TestRunCommandObservation,
        output_owner: Option<LauncherOutputOwner>,
        artifact: TestRunObservedArtifact,
    ) -> bool {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        let record = &inner.sessions[index];
        if record
            .pending_launcher_outputs
            .get(&snapshot.execution_id)
            .map(|output| output.owner)
            != output_owner
            || (output_owner == Some(LauncherOutputOwner::CodexItem)
                && !matches!(provenance, EngramObservationProvenance::Runtime { token, turn_generation }
                    if record.runtime.matches_runtime_token(token) && *turn_generation == snapshot.turn_generation))
        {
            return false;
        }
        let Some(current) = inner.test_run_observations.get(&snapshot.execution_id) else {
            return false;
        };
        // A monitor can project a live launcher as unconfirmed during disk I/O.
        // Only accept that exact transition; interruptions and custody changes still fail.
        if snapshot.has_unconfirmed_launch() && current.summary.state == TestRunState::Unknown {
            test_run_observation_launch_unconfirmed(&mut snapshot);
        }
        if !test_run_artifact_observation_matches_snapshot(current, &snapshot) {
            return false;
        }
        let mut updated = current.clone();
        if updated
            .artifact
            .as_ref()
            .is_some_and(|earlier| earlier != &artifact)
        {
            return false;
        }
        updated.artifact = Some(artifact);
        updated.native_completion_refusal = None;
        inner
            .test_run_observations
            .insert(updated.execution_id.clone(), updated.clone());
        self.persist_test_command_observation_locked(&mut inner, updated);
        true
    }
}
