// Reused-item Codex command-terminal ownership classification and resolution.
//
// Owns: disambiguating typed and legacy Codex command terminals when an item
// ID is reused across turns in a collision involving a selected launch,
// separating artifact settlement from provider-terminal consumption, and
// resolving earlier-turn or idle terminals without downgrading ambiguous
// selected collisions to ambient key-based settlement.
//
// Does not own: capturing transient launcher output or provisional launch-call
// queues (`launcher_output.rs`), event dispatch (`events.rs`), or Engram
// carried-check settlement (`engram/turn_checks/reported_ends.rs`).

use crate::claude::EngramObservationProvenance;
use crate::codex::events::{CodexReportedEndTarget, take_shared_codex_late_command_end_excluding};
use crate::codex::launcher_output::{
    CodexLaunchCalls, CodexLauncherTurn, CodexReplyLocator, CodexRetiredCurrentMatch,
    CodexStreamLocatorStatus, codex_reply_exact_run_locator, codex_reply_locator_status_for,
};
#[cfg(windows)]
use crate::engram::check::engram_path_key;
use crate::engram::check::{
    EngramCommandExit, engram_check_command_like, engram_network_path,
    engram_observed_focused_launch,
};
use crate::engram::declared_tests::engram_declared_candidate;
use crate::engram::host_adapter::sha256_hex;
use crate::engram::turn_checks::{
    EngramCarriedCheck, EngramHost, EngramVerificationKind, EngramWriterAct,
    engram_mark_checks_overlapped_by, reported_command_fingerprint, reported_command_identity,
};
use crate::runtime::{CodexTurnState, SharedCodexSessionState};
use crate::session::RuntimeToken;
use crate::state::{AppState, SessionRecord, StateInner};
use crate::test_run::{
    TEST_RUN_PATH_MAX_BYTES, TestRunCausalBinding, TestRunCommandObservation, TestRunRegistration,
    TestRunState, is_selected_check_command, is_selected_codex_launcher_command,
    test_run_command_execution_id, test_run_path_key, test_run_runtime_identity,
};
use serde_json::Value;
#[cfg(test)]
use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path as FsPath;
#[cfg(not(windows))]
use std::path::PathBuf;

#[cfg(test)]
thread_local! {
    static CODEX_BOUND_DIRECTORY_REGISTRATION_VISITS: Cell<usize> = const { Cell::new(0) };
    static CODEX_REUSED_TERMINAL_OBSERVATION_VISITS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_codex_reused_terminal_operation_counts() {
    CODEX_BOUND_DIRECTORY_REGISTRATION_VISITS.with(|count| count.set(0));
    CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn codex_reused_terminal_operation_counts() -> (usize, usize) {
    (
        CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(Cell::get),
        CODEX_BOUND_DIRECTORY_REGISTRATION_VISITS.with(Cell::get),
    )
}

#[cfg(test)]
pub(crate) fn record_codex_terminal_observation_visit() {
    CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(|count| count.set(count.get() + 1));
}

/// Returns true only for actual `test-launcher.mjs` check invocations, never
/// for direct test commands (such as `cargo test -- --nocapture`) or ordinary
/// diagnostic commands (such as `node scripts/test-launcher.mjs summary <dir>`)
/// whose output may quote another run's `results:` path.
pub(super) fn codex_command_is_test_launcher(command: Option<&str>) -> bool {
    let Some(command) = command else {
        return false;
    };
    is_selected_codex_launcher_command(command)
        || EngramHost::recognized_check(command)
            .is_some_and(|check| EngramHost::launcher_arguments(&check).is_some())
        || engram_observed_focused_launch(command, &EngramObservationProvenance::Ambient).is_some()
}

/// Returns true for any recognized test check or test-launcher invocation,
/// keeping dropped direct-test terminals out of the post-turn non-test
/// visible-card fallback while allowing non-test commands (such as
/// `test-launcher.mjs summary <dir>` or `cargo build`) to finish their card.
pub(super) fn codex_command_is_recognized_test(command: Option<&str>) -> bool {
    let Some(command) = command else {
        return false;
    };
    codex_command_is_test_launcher(Some(command))
        || EngramHost::recognized_check(command)
            .is_some_and(|check| check.kind == EngramVerificationKind::Test)
}

fn runtime_tool_observations<'a>(
    inner: &'a StateInner,
    session: &str,
    runtime_identity: Option<String>,
    tool: String,
) -> Vec<&'a TestRunCommandObservation> {
    let bucket = (Some(session.to_owned()), runtime_identity, tool);
    let mut rows = Vec::new();
    for key in inner.test_run_observations.index().runtime_tool(&bucket) {
        if let Some(row) = inner.test_run_observations.get(key) {
            #[cfg(test)]
            CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(|count| count.set(count.get() + 1));
            rows.push(row);
        }
    }
    for key in inner.test_run_compacted.index().runtime_tool(&bucket) {
        if let Some(compacted) = inner.test_run_compacted.get(key) {
            for row in &compacted.observations {
                #[cfg(test)]
                CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(|count| count.set(count.get() + 1));
                if row.summary.owner_session_id == bucket.0
                    && row.runtime_identity == bucket.1
                    && row.tool_identity == bucket.2
                    && !inner.test_run_observations.contains_key(&row.execution_id)
                {
                    rows.push(row);
                }
            }
        }
    }
    rows
}

fn find_test_run_observation<'a>(
    inner: &'a StateInner,
    exec_id: &str,
) -> Option<&'a TestRunCommandObservation> {
    inner.test_run_observations.get(exec_id).or_else(|| {
        inner
            .test_run_compacted
            .index()
            .execution(exec_id)
            .filter_map(|key| inner.test_run_compacted.get(key))
            .flat_map(|compacted| compacted.observations.iter())
            .find(|row| row.execution_id == exec_id)
    })
}

fn execution_registrations<'a>(
    inner: &'a StateInner,
    exec_id: &str,
) -> Vec<&'a TestRunRegistration> {
    let mut rows = Vec::new();
    for key in inner
        .test_run_registrations
        .index()
        .causal_execution(exec_id)
    {
        if let Some(reg) = inner.test_run_registrations.get(key) {
            #[cfg(test)]
            CODEX_BOUND_DIRECTORY_REGISTRATION_VISITS.with(|count| count.set(count.get() + 1));
            rows.push(reg);
        }
    }
    for key in inner.test_run_compacted.index().causal_execution(exec_id) {
        if !inner.test_run_registrations.contains_key(key)
            && let Some(reg) = inner
                .test_run_compacted
                .get(key)
                .and_then(|compacted| compacted.registration.as_ref())
        {
            #[cfg(test)]
            CODEX_BOUND_DIRECTORY_REGISTRATION_VISITS.with(|count| count.set(count.get() + 1));
            rows.push(reg);
        }
    }
    rows
}

fn find_test_run_registration<'a>(
    inner: &'a StateInner,
    run_id: &str,
) -> Option<&'a TestRunRegistration> {
    inner.test_run_registrations.get(run_id).or_else(|| {
        inner
            .test_run_compacted
            .get(run_id)
            .and_then(|compacted| compacted.registration.as_ref())
    })
}

fn artifact_run_owned_by_observation(
    inner: &StateInner,
    reply_run_id: &str,
    reply_path_key: &str,
) -> bool {
    artifact_run_owned_by_observation_with(inner, reply_run_id, |stored| {
        test_run_path_key(stored) == reply_path_key
    })
}

fn artifact_run_owned_by_observation_native(
    inner: &StateInner,
    reply_run_id: &str,
    reply_path: &FsPath,
) -> bool {
    artifact_run_owned_by_observation_with(inner, reply_run_id, |stored| {
        codex_collision_run_dir_matches(FsPath::new(stored), reply_path)
    })
}

fn artifact_run_owned_by_observation_with(
    inner: &StateInner,
    reply_run_id: &str,
    dir_matches: impl Fn(&str) -> bool,
) -> bool {
    let matches_reply = |row: &TestRunCommandObservation| {
        row.artifact.as_ref().is_some_and(|artifact| {
            artifact.run_id == reply_run_id && dir_matches(&artifact.run_directory)
        })
    };
    inner
        .test_run_observations
        .index()
        .artifact_run(reply_run_id)
        .filter_map(|key| inner.test_run_observations.get(key))
        .inspect(|_| {
            #[cfg(test)]
            CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(|count| count.set(count.get() + 1));
        })
        .any(matches_reply)
        || inner
            .test_run_compacted
            .index()
            .artifact_run(reply_run_id)
            .filter_map(|key| inner.test_run_compacted.get(key))
            .flat_map(|compacted| compacted.observations.iter())
            .inspect(|_| {
                #[cfg(test)]
                CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(|count| count.set(count.get() + 1));
            })
            .any(matches_reply)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexReusedTerminalOwnership {
    /// No selected-launch reused-item collision; proceed with normal routing.
    Unambiguous,
    /// Duplicate mirror of an already-handled current- or earlier-generation
    /// terminal; no-op.
    AlreadyHandled,
    /// Independent run-directory or command-identity evidence proves this
    /// terminal belongs to the live (unsettled) current-generation command.
    CurrentGeneration {
        execution_id: Option<String>,
        locator_key: Option<String>,
    },
    /// Independent run-directory evidence proves this terminal belongs to a
    /// specific earlier-generation command.
    EarlierGeneration {
        execution_id: Option<String>,
        carried_run_dir_key: Option<String>,
        locator_key: String,
        allow_unbound_observation: bool,
    },
    /// No current-generation owner competes on this item ID and an unmatched
    /// RUN locator uniquely resolves to a single open unbound earlier target.
    EarlierUnboundLocator {
        execution_id: Option<String>,
        locator_key: String,
    },
    /// No current-generation owner competes on this item ID and an outputless
    /// terminal uniquely resolves to a single open/pending earlier execution.
    EarlierUniqueNoLocator { execution_id: Option<String> },
    /// Collision involving a selected launch across generations without
    /// independent proof for either owner.
    Ambiguous,
    /// Indistinguishable pure-ordinary reused-item collision already settled
    /// atomically inside the `StateInner` critical section (markers installed,
    /// observations + carried checks + active check settled `Unknown`).
    AmbiguousOrdinarySettled { affects_current: bool },
    /// Late terminal carrying a literal uncontradicted bound `RUN <dir>` locator
    /// and matching command for a collision-retained execution: its exact
    /// marker was already cleared atomically under `StateInner`.
    ExactCollisionMarkerCleared { locator_key: String },
}

impl CodexReusedTerminalOwnership {
    pub(super) fn current_settlement(&self) -> (Option<String>, Option<String>) {
        match self {
            Self::CurrentGeneration {
                execution_id,
                locator_key,
            } => (execution_id.clone(), locator_key.clone()),
            _ => (None, None),
        }
    }
}

pub(super) fn codex_item_is_confirmed_declined(item: &Value) -> bool {
    item.get("status").and_then(Value::as_str) == Some("declined")
        && item.get("exitCode").and_then(Value::as_i64).is_none()
}

/// Shared predicate for whether an accepted Codex terminal represents a clean
/// confirmed `declined` abandonment (used identically by `RetiredCodexCommand`
/// retirement and `consumed_codex_terminal_executions` FIFO recording).
pub(super) fn codex_terminal_is_clean_declined_abandonment(
    provisional_turn: bool,
    settled_loc: Option<&str>,
    active_capture_id: Option<&(String, CodexLauncherTurn, String)>,
    turn_state: &CodexTurnState,
    item: &Value,
    reused_ownership: &CodexReusedTerminalOwnership,
) -> bool {
    let stream_was_non_clean = active_capture_id
        .and_then(|id| turn_state.launcher_output.get(id))
        .is_some_and(|output| {
            !matches!(
                output.observed_stream_status(),
                CodexStreamLocatorStatus::CleanEmpty
            )
        });
    !provisional_turn
        && settled_loc.is_none()
        && !stream_was_non_clean
        && codex_item_is_confirmed_declined(item)
        && matches!(
            reused_ownership,
            CodexReusedTerminalOwnership::CurrentGeneration {
                locator_key: None,
                ..
            } | CodexReusedTerminalOwnership::Unambiguous
        )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_codex_visible_command_terminal(
    state: &AppState,
    session_id: &str,
    runtime_token: &RuntimeToken,
    is_command_execution: bool,
    matches_session_thread: bool,
    turn_started: bool,
    provisional_turn: bool,
    runtime_generation: Option<u64>,
    item_key: Option<&str>,
    item: &Value,
    active_capture_id: Option<&(String, CodexLauncherTurn, String)>,
    reused_ownership: &CodexReusedTerminalOwnership,
    turn_state: &mut CodexTurnState,
    launch_calls: &mut CodexLaunchCalls,
    completion_accepted: &mut bool,
) {
    if !is_command_execution || !matches_session_thread {
        return;
    }
    let is_terminal_exit = EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished;
    let (settled_exec, settled_loc) = reused_ownership.current_settlement();
    let declined_abandoned = codex_terminal_is_clean_declined_abandonment(
        provisional_turn,
        settled_loc.as_deref(),
        active_capture_id,
        turn_state,
        item,
        reused_ownership,
    );
    if turn_started
        && is_terminal_exit
        && let Some(id) = active_capture_id
    {
        turn_state.launcher_output.remove(id);
    }
    if item.get("command").and_then(Value::as_str).is_some()
        && let Some(key) = item_key
    {
        *completion_accepted = true;
        let had_current_call = launch_calls.current_call_state(key, runtime_generation).0;
        // Retire the active call before acquiring `StateInner` so a concurrent
        // registration Phase 2 cannot observe a stale live token after a real
        // provider terminal has been accepted.
        let settled_exit = (!provisional_turn).then(|| EngramHost::codex_command_exit(item));
        launch_calls.retire_active_terminal_item_with_settlement(
            key,
            runtime_generation,
            item,
            settled_exec.clone(),
            settled_loc,
            provisional_turn,
            declined_abandoned,
            settled_exit,
        );
        if is_terminal_exit
            && turn_started
            && !provisional_turn
            && !had_current_call
            && matches!(
                reused_ownership,
                CodexReusedTerminalOwnership::CurrentGeneration {
                    execution_id: None,
                    locator_key: None,
                }
            )
        {
            launch_calls.retire_completion_only_terminal_item(key, runtime_generation, item);
        }
        if is_terminal_exit {
            state.mark_codex_provider_terminal_consumed_if_observed(
                session_id,
                runtime_token,
                runtime_generation,
                key,
                settled_exec.as_deref(),
                declined_abandoned,
            );
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoundOrdinaryEarlierTarget {
    pub(crate) execution_id: String,
    pub(crate) target_generation: u64,
    pub(crate) carried_run_dir_key: Option<String>,
    pub(crate) locator_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoundOrdinaryEarlierFallbackOutcome {
    Settle(BoundOrdinaryEarlierTarget),
    ExactCollisionMarkerCleared { locator_key: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexEarlierLocatorResolution {
    /// Frame carried no valid RUN locator on a pure ordinary-only key.
    NoLocator,
    /// Frame carried no valid RUN locator on a key involving selected
    /// ownership, and exactly one execution (counting open and settled rows)
    /// matched and still needs its provider end.
    MatchedUniqueNoLocator { execution_id: Option<String> },
    /// Frame carried a valid RUN locator not owned by any settled row or
    /// different registration, and at least one unbound open earlier target
    /// exists (and for selected keys, uniquely proven across open and settled
    /// executions); filter out any target already bound to a different locator.
    UnboundLocator {
        execution_id: Option<String>,
        locator_key: String,
    },
    /// Frame carried a valid RUN locator that resolved to open earlier
    /// target(s) and has not already been handled.
    MatchedOpen {
        execution_id: Option<String>,
        carried_run_dir_key: Option<String>,
        locator_key: String,
    },
    /// Frame carried a valid RUN locator that is confirmed already handled or
    /// settled on an earlier generation (not the excluded current generation).
    AlreadyHandledEarlier,
    /// Frame carried a valid RUN locator (or ambiguous selected outputless
    /// mirror) that belongs to the excluded generation, is ambiguous, or
    /// matches no open earlier target; drop as a no-op without downgrading to
    /// wildcard.
    DropNoOp,
    /// Indistinguishable pure-ordinary reused-item collision across open
    /// earlier executions already settled atomically under `StateInner`.
    AmbiguousOrdinarySettled,
    /// Late terminal carrying a literal uncontradicted bound `RUN <dir>` locator
    /// and matching command for a collision-retained execution: its exact
    /// marker was already cleared atomically under `StateInner`.
    ExactCollisionMarkerCleared { locator_key: String },
    /// Live contradictory ordinary terminal whose `turnId` independently proves
    /// a closed earlier generation awaiting provider completion.
    ContradictoryProvenEarlier { turn_generation: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodexEventTurnFence {
    Untagged,
    KnownGeneration(u64),
    UnknownTagged,
}

impl CodexEventTurnFence {
    fn known_generation(self) -> Option<u64> {
        match self {
            Self::KnownGeneration(turn_gen) => Some(turn_gen),
            Self::Untagged | Self::UnknownTagged => None,
        }
    }
}

/// Returns `true` when an explicit earlier `turnId` that missed the bounded
/// `codex_turn_generations` cache must be refused from weak no-locator /
/// unmatched-locator matching so it cannot settle a different generation.
/// Preserves single-generation non-reused carried checks whose turn never had
/// a confirmed native turn ID before completion.
fn codex_unknown_tagged_turn_must_refuse(
    record: &SessionRecord,
    runtime: &RuntimeToken,
    key: &str,
    earlier_rows: &[&TestRunCommandObservation],
    open_carried: &[&EngramCarriedCheck],
) -> bool {
    let engram = &record.engram;
    let mut exec_ids: HashSet<&str> = HashSet::new();
    for row in earlier_rows {
        exec_ids.insert(row.execution_id.as_str());
    }
    for carried in open_carried {
        if let Some(exec_id) = carried.execution_id.as_deref() {
            exec_ids.insert(exec_id);
        }
    }
    for running in &engram.running_codex_tests {
        if running.key == key && running.runtime == *runtime {
            if let Some(exec_id) = running.execution_id.as_deref() {
                if engram.is_collision_retained_codex_execution(exec_id) {
                    return true;
                }
                exec_ids.insert(exec_id);
            }
        }
    }
    if exec_ids.len() > 1 || (earlier_rows.is_empty() && open_carried.len() > 1) {
        return true;
    }
    if earlier_rows
        .iter()
        .any(|row| engram.has_codex_turn_id_for_generation(runtime, row.turn_generation))
    {
        return true;
    }
    if earlier_rows.is_empty() {
        for carried in open_carried {
            if let Some(exec_id) = carried.execution_id.as_deref()
                && engram
                    .codex_turn_generations
                    .iter()
                    .any(|(rt, _, turn_gen)| {
                        if rt != runtime {
                            return false;
                        }
                        let prov = EngramObservationProvenance::Runtime {
                            token: runtime.clone(),
                            turn_generation: *turn_gen,
                        };
                        test_run_command_execution_id(record, &prov, key) == exec_id
                    })
            {
                return true;
            }
        }
    }
    false
}

enum OrdinaryEarlierDecision {
    Resolution(CodexEarlierLocatorResolution),
    Collision {
        competing_execution_ids: Vec<String>,
        competing_carried_identities: Vec<(String, usize)>,
    },
}

enum OrdinaryCurrentDecision {
    Ownership(CodexReusedTerminalOwnership),
    /// Step 1b unowned turnless/provisional duplicate on a key whose history is
    /// exclusively cleanly settled (no current-turn state, no open/carried/
    /// retained earlier state, and no live reported start or running worktree):
    /// drop without creating a current-turn card or observation, while fencing
    /// peer checks via `EngramWriterAct::UnreportedCommand` under the same lock.
    DropUnreportedDuplicate,
    Collision {
        competing_execution_ids: Vec<String>,
        competing_carried_identities: Vec<(String, usize)>,
        affects_current: bool,
        retain_collision_markers: bool,
    },
    Cleanup {
        execution_id: String,
        locator_key: String,
    },
}

#[allow(clippy::too_many_arguments)]
fn codex_row_is_clean_closed_matching(
    inner: &StateInner,
    index: usize,
    runtime: &RuntimeToken,
    key: &str,
    command: &str,
    item_cwd_key: Option<&str>,
    row: &TestRunCommandObservation,
) -> bool {
    let engram = &inner.sessions[index].engram;
    !engram.is_collision_retained_codex_execution(&row.execution_id)
        && !AppState::codex_execution_awaits_provider_end_locked(
            inner,
            index,
            runtime,
            key,
            &row.execution_id,
        )
        && EngramHost::reported_command_matches_observation(command, row)
        && codex_provider_cwd_matches_execution(
            inner,
            index,
            runtime,
            item_cwd_key,
            Some(&row.execution_id),
        )
        && (row.summary.ended_at.is_some() || engram.has_consumed_codex_terminal(&row.execution_id))
}

fn codex_earlier_row_needs_provider_end(
    record: &SessionRecord,
    row: &TestRunCommandObservation,
    key: &str,
    reply_path_key: &str,
    reply_path: Option<&FsPath>,
) -> bool {
    if record
        .engram
        .is_collision_retained_codex_execution(&row.execution_id)
        || record.engram.has_consumed_codex_terminal(&row.execution_id)
    {
        return false;
    }
    if row.summary.ended_at.is_none() {
        return true;
    }
    record
        .pending_launcher_outputs
        .contains_key(&row.execution_id)
        || record.engram.carried_checks.iter().any(|carried| {
            carried.ends_by_report
                && carried.check.key == key
                && carried.check.end.is_none()
                && (carried.execution_id.as_deref() == Some(row.execution_id.as_str())
                    || (carried.execution_id.is_none()
                        && carried.run_directory.as_ref().is_some_and(|dir| {
                            reply_path.map_or_else(
                                || test_run_path_key(&dir.to_string_lossy()) == reply_path_key,
                                |path| codex_collision_run_dir_matches(dir, path),
                            )
                        })))
        })
        || record.engram.running_codex_tests.iter().any(|running| {
            running.key == key && running.execution_id.as_deref() == Some(row.execution_id.as_str())
        })
}

pub(crate) fn codex_execution_bound_to_other_directory(
    inner: &StateInner,
    session: &str,
    exec_id: &str,
    reply_path_key: &str,
) -> bool {
    find_test_run_observation(inner, exec_id).is_some_and(|row| {
        row.artifact
            .as_ref()
            .is_some_and(|artifact| test_run_path_key(&artifact.run_directory) != reply_path_key)
    }) || execution_registrations(inner, exec_id)
        .into_iter()
        .any(|registration| {
            registration.initiating_session_id == session
                && registration
                    .causal_binding
                    .as_ref()
                    .is_some_and(|binding| binding.execution_id() == exec_id)
                && test_run_path_key(&registration.run_directory) != reply_path_key
        })
}

fn codex_execution_bound_to_other_native_directory(
    inner: &StateInner,
    session: &str,
    exec_id: &str,
    reply_path: &FsPath,
) -> bool {
    find_test_run_observation(inner, exec_id).is_some_and(|row| {
        row.artifact.as_ref().is_some_and(|artifact| {
            !codex_collision_run_dir_matches(FsPath::new(&artifact.run_directory), reply_path)
        })
    }) || execution_registrations(inner, exec_id)
        .into_iter()
        .any(|registration| {
            registration.initiating_session_id == session
                && registration
                    .causal_binding
                    .as_ref()
                    .is_some_and(|binding| binding.execution_id() == exec_id)
                && !codex_collision_run_dir_matches(
                    FsPath::new(&registration.run_directory),
                    reply_path,
                )
        })
}

fn codex_row_is_selected(
    inner: &StateInner,
    session: &str,
    row: &TestRunCommandObservation,
) -> bool {
    row.selected_launch
        || execution_registrations(inner, &row.execution_id)
            .into_iter()
            .any(|registration| {
                registration.initiating_session_id == session
                    && matches!(
                        registration.causal_binding.as_ref(),
                        Some(TestRunCausalBinding::SelectedLaunch { execution_id, .. })
                            if execution_id == &row.execution_id
                    )
            })
}

pub(super) fn codex_guarded_provider_cwd_key(cwd: Option<&str>) -> Option<String> {
    let cwd = cwd?;
    if !FsPath::new(cwd).is_absolute()
        || cwd.len() > TEST_RUN_PATH_MAX_BYTES
        || engram_network_path(cwd)
    {
        return None;
    }
    #[cfg(windows)]
    {
        Some(engram_path_key(FsPath::new(cwd)))
    }
    #[cfg(not(windows))]
    {
        // On POSIX, compare guarded native path components without replacing
        // literal backslashes, folding case, or doing lossy UTF-8 conversion.
        let mut normalized = PathBuf::new();
        for component in FsPath::new(cwd).components() {
            normalized.push(component.as_os_str());
        }
        normalized.into_os_string().into_string().ok()
    }
}

fn codex_provider_cwd_matches_execution(
    inner: &StateInner,
    index: usize,
    runtime: &RuntimeToken,
    item_cwd_key: Option<&str>,
    exec_id: Option<&str>,
) -> bool {
    let (Some(item_cwd), Some(exec_id)) = (item_cwd_key, exec_id) else {
        return true;
    };
    let Some(recorded_cwd) = inner.sessions[index]
        .engram
        .codex_execution_cwd(runtime, exec_id)
    else {
        return true;
    };
    recorded_cwd == item_cwd
}

fn codex_command_matches_collision_retained_execution(
    inner: &StateInner,
    index: usize,
    exec_id: &str,
    command: &str,
) -> bool {
    if let Some(row) = find_test_run_observation(inner, exec_id) {
        return EngramHost::reported_command_matches_observation(command, row);
    }
    let identity = reported_command_identity(command);
    let fp = reported_command_fingerprint(&identity);
    inner.sessions[index]
        .engram
        .collision_retained_command_fingerprint(exec_id)
        == Some(fp.as_str())
}

#[allow(clippy::too_many_arguments)]
fn codex_has_matching_collision_retained(
    inner: &StateInner,
    index: usize,
    session: &str,
    runtime: &RuntimeToken,
    key: &str,
    command: &str,
    item_cwd_key: Option<&str>,
    unbound_reply_path: Option<&FsPath>,
) -> bool {
    inner.sessions[index]
        .engram
        .running_codex_tests
        .iter()
        .any(|running| {
            running.key == key
                && running.runtime == *runtime
                && running.execution_id.as_deref().is_some_and(|exec_id| {
                    inner.sessions[index]
                        .engram
                        .is_collision_retained_codex_execution(exec_id)
                        && codex_command_matches_collision_retained_execution(
                            inner, index, exec_id, command,
                        )
                        && codex_provider_cwd_matches_execution(
                            inner,
                            index,
                            runtime,
                            item_cwd_key,
                            Some(exec_id),
                        )
                        && unbound_reply_path.is_none_or(|reply_path| {
                            !codex_execution_bound_to_other_native_directory(
                                inner, session, exec_id, reply_path,
                            )
                        })
                })
        })
}

/// Native directory equality for collision-retained `RUN <dir>` marker cleanup:
/// on Unix compares `Path` directly (preserving literal backslashes and case,
/// zero I/O); on Windows preserves existing `test_run_path_key` semantics.
fn codex_collision_run_dir_matches(stored: &FsPath, reply: &FsPath) -> bool {
    #[cfg(windows)]
    {
        test_run_path_key(&stored.to_string_lossy()) == test_run_path_key(&reply.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        stored == reply
    }
}

#[allow(clippy::too_many_arguments)]
fn codex_collision_retained_matches_reply(
    inner: &StateInner,
    index: usize,
    session: &str,
    runtime: &RuntimeToken,
    exclude_generation: Option<u64>,
    proven_turn_generation: Option<u64>,
    key: &str,
    item_command: Option<&str>,
    reply_run_id: &str,
    reply_path: &FsPath,
) -> Option<String> {
    let command = item_command?;
    let mut matched: Vec<String> = Vec::new();
    for running in &inner.sessions[index].engram.running_codex_tests {
        if running.key != key || running.runtime != *runtime {
            continue;
        }
        let Some(exec_id) = running.execution_id.as_deref() else {
            continue;
        };
        if !inner.sessions[index]
            .engram
            .is_collision_retained_codex_execution(exec_id)
        {
            continue;
        }
        if let Some(excluded) = exclude_generation
            && find_test_run_observation(inner, exec_id)
                .is_some_and(|row| row.turn_generation == excluded)
        {
            continue;
        }
        if let Some(proven_gen) = proven_turn_generation
            && find_test_run_observation(inner, exec_id)
                .is_some_and(|row| row.turn_generation != proven_gen)
        {
            continue;
        }
        if !codex_command_matches_collision_retained_execution(inner, index, exec_id, command) {
            continue;
        }
        let locator_bound = find_test_run_observation(inner, exec_id).is_some_and(|row| {
            row.artifact.as_ref().is_some_and(|artifact| {
                artifact.run_id == reply_run_id
                    && codex_collision_run_dir_matches(
                        FsPath::new(&artifact.run_directory),
                        reply_path,
                    )
            })
        }) || find_test_run_registration(inner, reply_run_id).is_some_and(
            |registration| {
                registration.initiating_session_id == session
                    && codex_collision_run_dir_matches(
                        FsPath::new(&registration.run_directory),
                        reply_path,
                    )
                    && registration
                        .causal_binding
                        .as_ref()
                        .is_some_and(|binding| binding.execution_id() == exec_id)
            },
        ) || inner.sessions[index].engram.carried_checks.iter().any(
            |carried| {
                carried.execution_id.as_deref() == Some(exec_id)
                    && carried
                        .run_directory
                        .as_deref()
                        .is_some_and(|dir| codex_collision_run_dir_matches(dir, reply_path))
            },
        );
        if locator_bound && !matched.iter().any(|existing| existing == exec_id) {
            matched.push(exec_id.to_owned());
        }
    }
    match matched.as_slice() {
        [single] => Some(single.clone()),
        _ => None,
    }
}

/// Confirmed earlier ordinary turn-generation proof separated from mixed-key
/// classification. `Conflicting` applies key-agnostically (both pure-ordinary
/// and mixed keys) whenever closed-turn replay context and an explicit native
/// `event_turn_id` disagree or an unknown tag accompanies closed replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfirmedEarlierOrdinaryGen {
    None,
    Confirmed(u64),
    UnknownTagged,
    Conflicting,
}

impl ConfirmedEarlierOrdinaryGen {
    fn from_option(generation: Option<u64>) -> Self {
        match generation {
            Some(generation) => Self::Confirmed(generation),
            None => Self::None,
        }
    }
}

/// Resolves an outputless earlier terminal on a key when selected ownership or
/// pure-ordinary executions may collide across turns. Selected keys keep exact
/// selected uniqueness unchanged; pure ordinary keys fence by proven native
/// `turnId` generation when known, compare guarded provider `cwd` like-for-like,
/// settle concurrent open collisions `Unknown` with retained markers, shield
/// against unresolved collision tails, and otherwise route uniquely.
#[allow(clippy::too_many_arguments)]
fn resolve_codex_earlier_no_locator_locked(
    inner: &StateInner,
    index: usize,
    session: &str,
    runtime: &RuntimeToken,
    exclude_generation: Option<u64>,
    confirmed_earlier_ordinary_generation: ConfirmedEarlierOrdinaryGen,
    reply_is_contradictory: bool,
    key: &str,
    item: &Value,
    turn_fence: CodexEventTurnFence,
    current_involves_selected: bool,
    earlier_rows: &[&TestRunCommandObservation],
) -> OrdinaryEarlierDecision {
    if confirmed_earlier_ordinary_generation == ConfirmedEarlierOrdinaryGen::Conflicting {
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    let open_carried: Vec<_> = inner.sessions[index]
        .engram
        .carried_checks
        .iter()
        .filter(|carried| {
            carried.ends_by_report && carried.check.key == key && carried.check.end.is_none()
        })
        .collect();
    let item_is_selected = item
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(is_selected_codex_launcher_command);
    let earlier_involves_selected = item_is_selected
        || earlier_rows
            .iter()
            .any(|row| codex_row_is_selected(inner, session, row))
        || open_carried
            .iter()
            .any(|carried| is_selected_check_command(&carried.check.command));
    let key_involves_selected = current_involves_selected || earlier_involves_selected;
    if !key_involves_selected {
        if matches!(turn_fence, CodexEventTurnFence::UnknownTagged)
            && codex_unknown_tagged_turn_must_refuse(
                &inner.sessions[index],
                runtime,
                key,
                earlier_rows,
                &open_carried,
            )
        {
            // An explicit earlier turn tag whose generation is absent from the
            // bounded cache (e.g. FIFO eviction) must stay distinct from a
            // tagless terminal on a reused or differently-tagged key so weak
            // matching cannot settle another generation.
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        let proven_turn_generation = turn_fence.known_generation();
        let Some(command) = item.get("command").and_then(Value::as_str) else {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        };
        let item_cwd_key = codex_guarded_provider_cwd_key(item.get("cwd").and_then(Value::as_str));
        let record = &inner.sessions[index];
        let engram = &record.engram;
        let proven_exec_id = proven_turn_generation.map(|turn_gen| {
            let prov = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: turn_gen,
            };
            test_run_command_execution_id(record, &prov, key)
        });
        let scoped_earlier_rows: Vec<&TestRunCommandObservation> = earlier_rows
            .iter()
            .copied()
            .filter(|row| {
                proven_turn_generation.is_none_or(|turn_gen| row.turn_generation == turn_gen)
            })
            .collect();
        let scoped_open_carried: Vec<_> = open_carried
            .iter()
            .copied()
            .filter(|carried| {
                proven_exec_id
                    .as_deref()
                    .is_none_or(|expected| carried.execution_id.as_deref() == Some(expected))
            })
            .collect();
        let open_earlier_rows: Vec<&TestRunCommandObservation> = scoped_earlier_rows
            .iter()
            .copied()
            .filter(|row| {
                AppState::codex_execution_awaits_provider_end_locked(
                    inner,
                    index,
                    runtime,
                    key,
                    &row.execution_id,
                ) && EngramHost::reported_command_matches_observation(command, row)
                    && codex_provider_cwd_matches_execution(
                        inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        Some(&row.execution_id),
                    )
            })
            .collect();
        let open_matching_carried: Vec<_> = scoped_open_carried
            .iter()
            .copied()
            .filter(|carried| {
                !carried
                    .execution_id
                    .as_deref()
                    .is_some_and(|exec_id| engram.has_consumed_codex_terminal(exec_id))
                    && EngramHost::reported_command_matches_carried(command, carried)
                    && codex_provider_cwd_matches_execution(
                        inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        carried.execution_id.as_deref(),
                    )
            })
            .collect();
        let mut open_exec_ids: Vec<String> = Vec::new();
        let mut seen_exec_ids: HashSet<&str> = HashSet::new();
        for row in &open_earlier_rows {
            if seen_exec_ids.insert(row.execution_id.as_str()) {
                open_exec_ids.push(row.execution_id.clone());
            }
        }
        let mut untagged_open_carried = 0usize;
        let mut competing_carried_identities = Vec::new();
        for carried in &open_matching_carried {
            competing_carried_identities
                .push((carried.check.host_turn_ref.clone(), carried.check.sequence));
            if let Some(exec_id) = carried.execution_id.as_deref() {
                if seen_exec_ids.insert(exec_id) {
                    open_exec_ids.push(exec_id.to_owned());
                }
            } else {
                untagged_open_carried += 1;
            }
        }
        let open_competing_count = open_exec_ids.len() + untagged_open_carried;
        let has_any_collision_retained_on_key = engram.running_codex_tests.iter().any(|running| {
            running.key == key
                && running.runtime == *runtime
                && running
                    .execution_id
                    .as_deref()
                    .is_some_and(|exec_id| engram.is_collision_retained_codex_execution(exec_id))
        });
        let has_matching_collision_retained = proven_turn_generation.is_none()
            && codex_has_matching_collision_retained(
                inner,
                index,
                session,
                runtime,
                key,
                command,
                item_cwd_key.as_deref(),
                None,
            );
        let has_clean_done_matching = scoped_earlier_rows.iter().any(|row| {
            codex_row_is_clean_closed_matching(
                inner,
                index,
                runtime,
                key,
                command,
                item_cwd_key.as_deref(),
                row,
            )
        });
        // Without a proven earlier turn tag or RUN locator, a matching already-
        // closed execution in the same `(runtime, key, command, cwd)` scope
        // strips this idle/late terminal of unambiguity (it is indistinguishable
        // from a duplicate mirror of that closed execution). Drop as `DropNoOp`
        // ahead of both `Collision` and `MatchedUniqueNoLocator` so open earlier
        // executions and their overlap markers remain intact until independent
        // proof or bounded lifecycle settlement.
        if proven_turn_generation.is_none() && has_clean_done_matching && open_competing_count > 0 {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        if open_competing_count >= 2
            || (open_competing_count == 1 && has_matching_collision_retained)
        {
            return OrdinaryEarlierDecision::Collision {
                competing_execution_ids: open_exec_ids,
                competing_carried_identities,
            };
        }
        if open_competing_count == 1 {
            return OrdinaryEarlierDecision::Resolution(match open_exec_ids.into_iter().next() {
                Some(exec_id) => CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
                    execution_id: Some(exec_id),
                },
                None => CodexEarlierLocatorResolution::NoLocator,
            });
        }
        if has_any_collision_retained_on_key {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        let has_done_matching = has_clean_done_matching
            || scoped_earlier_rows.iter().any(|row| {
                EngramHost::reported_command_matches_observation(command, row)
                    && codex_provider_cwd_matches_execution(
                        inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        Some(&row.execution_id),
                    )
                    && (row.summary.ended_at.is_some()
                        || engram.has_consumed_codex_terminal(&row.execution_id))
            });
        if has_done_matching {
            return OrdinaryEarlierDecision::Resolution(
                CodexEarlierLocatorResolution::AlreadyHandledEarlier,
            );
        }
        if proven_turn_generation.is_some()
            || !open_carried.is_empty()
            || earlier_rows
                .iter()
                .any(|row| row.summary.ended_at.is_none())
        {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::NoLocator);
    }
    if confirmed_earlier_ordinary_generation == ConfirmedEarlierOrdinaryGen::UnknownTagged
        && !item_is_selected
        && codex_unknown_tagged_turn_must_refuse(
            &inner.sessions[index],
            runtime,
            key,
            earlier_rows,
            &open_carried,
        )
    {
        // Preserve the explicit unknown-tag fence for ordinary terminal
        // candidates on mixed keys (e.g. a foreign older turn ID evicted from
        // the bounded turn-ID cache while selected C is active) so it never
        // downgrades to Untagged / NoLocator -> ByCommand on carried ordinary A.
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    if let ConfirmedEarlierOrdinaryGen::Confirmed(closed_gen) =
        confirmed_earlier_ordinary_generation
    {
        if exclude_generation == Some(closed_gen) || item_is_selected {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        let Some(command) = item.get("command").and_then(Value::as_str) else {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        };
        let item_cwd_key = codex_guarded_provider_cwd_key(item.get("cwd").and_then(Value::as_str));
        let record = &inner.sessions[index];
        let engram = &record.engram;
        let expected_exec_id = test_run_command_execution_id(
            record,
            &EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: closed_gen,
            },
            key,
        );
        // Deliberately broad conservative veto on contradictory replies: any
        // competing open ordinary execution with a matching command causes
        // `DropNoOp` so neither execution can be misattributed.
        let other_open_matching_ordinary = earlier_rows.iter().any(|row| {
            row.turn_generation != closed_gen
                && !row.selected_launch
                && !codex_row_is_selected(inner, session, row)
                && AppState::codex_execution_awaits_provider_end_locked(
                    inner,
                    index,
                    runtime,
                    key,
                    &row.execution_id,
                )
                && EngramHost::reported_command_matches_observation(command, row)
        }) || open_carried.iter().any(|carried| {
            carried.execution_id.as_deref() != Some(expected_exec_id.as_str())
                && !is_selected_check_command(&carried.check.command)
                && EngramHost::reported_command_matches_carried(command, carried)
        });
        if reply_is_contradictory && other_open_matching_ordinary {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        let eligible_rows: Vec<&TestRunCommandObservation> = earlier_rows
            .iter()
            .copied()
            .filter(|row| {
                row.turn_generation == closed_gen
                    && row.execution_id == expected_exec_id
                    && !row.selected_launch
                    && !codex_row_is_selected(inner, session, row)
                    && AppState::codex_execution_awaits_provider_end_locked(
                        inner,
                        index,
                        runtime,
                        key,
                        &row.execution_id,
                    )
                    && !engram.is_collision_retained_codex_execution(&row.execution_id)
                    && EngramHost::reported_command_matches_observation(command, row)
                    && codex_provider_cwd_matches_execution(
                        inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        Some(&row.execution_id),
                    )
            })
            .collect();
        let any_row_for_expected = earlier_rows
            .iter()
            .any(|row| row.execution_id == expected_exec_id);
        let eligible_carried: Vec<_> = open_carried
            .iter()
            .copied()
            .filter(|carried| {
                carried.execution_id.as_deref() == Some(expected_exec_id.as_str())
                    && !is_selected_check_command(&carried.check.command)
                    && !engram.has_consumed_codex_terminal(&expected_exec_id)
                    && !engram.is_collision_retained_codex_execution(&expected_exec_id)
                    && EngramHost::reported_command_matches_carried(command, carried)
                    && codex_provider_cwd_matches_execution(
                        inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        Some(expected_exec_id.as_str()),
                    )
            })
            .collect();
        if eligible_rows.len() > 1
            || (eligible_rows.is_empty() && (any_row_for_expected || eligible_carried.is_empty()))
        {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        return OrdinaryEarlierDecision::Resolution(
            CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
                execution_id: Some(expected_exec_id),
            },
        );
    }
    if !earlier_involves_selected {
        // Mixed key where only the current generation involves a selected
        // launch: disable new pure-ordinary collision settlement while keeping
        // the exact base ByCommand routing for ordinary earlier executions.
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::NoLocator);
    }
    let Some(command) = item.get("command").and_then(Value::as_str) else {
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    };
    // Count ALL matching executions (open, already-settled, and compacted rows,
    // plus any open carried check) using full normalized command identity
    // (including `--request-message-id`) so an older execution with a distinct
    // selector does not veto a uniquely matching pending run, while identical
    // command duplicates/retries stay refused.
    let matching_rows: Vec<&TestRunCommandObservation> = earlier_rows
        .iter()
        .copied()
        .filter(|row| EngramHost::reported_command_matches_observation(command, row))
        .collect();
    let matching_carried: Vec<_> = open_carried
        .into_iter()
        .filter(|carried| EngramHost::reported_command_matches_carried(command, carried))
        .collect();
    let mut matching_exec_ids: HashSet<&str> = matching_rows
        .iter()
        .map(|row| row.execution_id.as_str())
        .collect();
    let mut untagged_carried = 0usize;
    for carried in &matching_carried {
        if let Some(exec_id) = carried.execution_id.as_deref() {
            matching_exec_ids.insert(exec_id);
        } else {
            untagged_carried += 1;
        }
    }
    if matching_exec_ids.len() + untagged_carried > 1
        || (matching_exec_ids.is_empty() && untagged_carried == 0)
    {
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    if let Some(row) = matching_rows.first() {
        if !codex_earlier_row_needs_provider_end(&inner.sessions[index], row, key, "", None) {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        return OrdinaryEarlierDecision::Resolution(
            CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
                execution_id: Some(row.execution_id.clone()),
            },
        );
    }
    let carried = matching_carried[0];
    if carried.execution_id.as_deref().is_some_and(|exec_id| {
        inner.sessions[index]
            .engram
            .has_consumed_codex_terminal(exec_id)
    }) {
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
        execution_id: carried.execution_id.clone(),
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_codex_earlier_unmatched_locator_locked(
    inner: &StateInner,
    index: usize,
    session: &str,
    runtime: &RuntimeToken,
    exclude_generation: Option<u64>,
    confirmed_earlier_ordinary_generation: ConfirmedEarlierOrdinaryGen,
    key: &str,
    item: &Value,
    turn_fence: CodexEventTurnFence,
    current_involves_selected: bool,
    reply_run_id: &str,
    reply_path: &FsPath,
    reply_path_key: String,
    earlier_rows: &[&TestRunCommandObservation],
) -> OrdinaryEarlierDecision {
    if confirmed_earlier_ordinary_generation == ConfirmedEarlierOrdinaryGen::Conflicting {
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    let open_carried: Vec<_> = inner.sessions[index]
        .engram
        .carried_checks
        .iter()
        .filter(|carried| {
            carried.ends_by_report && carried.check.key == key && carried.check.end.is_none()
        })
        .collect();
    let item_is_selected = item
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(is_selected_codex_launcher_command);
    let involves_selected = current_involves_selected
        || item_is_selected
        || earlier_rows
            .iter()
            .any(|row| codex_row_is_selected(inner, session, row))
        || open_carried
            .iter()
            .any(|carried| is_selected_check_command(&carried.check.command));
    // Only a registration for another session, another directory, or an
    // explicit causal binding proves a different execution owns this run ID.
    // An ordinary registration of this session with `causal_binding: None`
    // still belongs to the unambiguous ordinary carried check below.
    let registration_proves_other_owner = find_test_run_registration(inner, reply_run_id)
        .is_some_and(|registration| {
            let dir_mismatch = if involves_selected {
                test_run_path_key(&registration.run_directory) != reply_path_key
            } else {
                !codex_collision_run_dir_matches(
                    FsPath::new(&registration.run_directory),
                    reply_path,
                )
            };
            registration.initiating_session_id != session
                || dir_mismatch
                || registration.causal_binding.is_some()
        });
    let other_observation_owns_reply = if involves_selected {
        artifact_run_owned_by_observation(inner, reply_run_id, &reply_path_key)
    } else {
        artifact_run_owned_by_observation_native(inner, reply_run_id, reply_path)
    };
    if registration_proves_other_owner || other_observation_owns_reply {
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    if !involves_selected {
        if matches!(turn_fence, CodexEventTurnFence::UnknownTagged)
            && codex_unknown_tagged_turn_must_refuse(
                &inner.sessions[index],
                runtime,
                key,
                earlier_rows,
                &open_carried,
            )
        {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        let proven_turn_generation = turn_fence.known_generation();
        // Pure ordinary: filter candidates against existing conflicting RUN
        // bindings FIRST so a third unregistered directory never invalidates
        // open executions already bound to distinct RUN directories.
        let Some(command) = item.get("command").and_then(Value::as_str) else {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        };
        let item_cwd_key = codex_guarded_provider_cwd_key(item.get("cwd").and_then(Value::as_str));
        let record = &inner.sessions[index];
        let engram = &record.engram;
        let proven_exec_id = proven_turn_generation.map(|turn_gen| {
            let prov = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: turn_gen,
            };
            test_run_command_execution_id(record, &prov, key)
        });
        let open_unbound_rows: Vec<&TestRunCommandObservation> = earlier_rows
            .iter()
            .copied()
            .filter(|row| {
                proven_turn_generation.is_none_or(|turn_gen| row.turn_generation == turn_gen)
                    && AppState::codex_execution_awaits_provider_end_locked(
                        inner,
                        index,
                        runtime,
                        key,
                        &row.execution_id,
                    )
                    && EngramHost::reported_command_matches_observation(command, row)
                    && codex_provider_cwd_matches_execution(
                        inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        Some(&row.execution_id),
                    )
                    && !codex_execution_bound_to_other_native_directory(
                        inner,
                        session,
                        &row.execution_id,
                        reply_path,
                    )
            })
            .collect();
        let open_unbound_carried: Vec<_> = open_carried
            .iter()
            .copied()
            .filter(|carried| {
                carried.run_directory.is_none()
                    && proven_exec_id
                        .as_deref()
                        .is_none_or(|expected| carried.execution_id.as_deref() == Some(expected))
                    && !carried
                        .execution_id
                        .as_deref()
                        .is_some_and(|exec_id| engram.has_consumed_codex_terminal(exec_id))
                    && EngramHost::reported_command_matches_carried(command, carried)
                    && codex_provider_cwd_matches_execution(
                        inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        carried.execution_id.as_deref(),
                    )
                    && carried.execution_id.as_deref().is_none_or(|exec_id| {
                        !codex_execution_bound_to_other_native_directory(
                            inner, session, exec_id, reply_path,
                        )
                    })
            })
            .collect();
        let mut unbound_exec_ids = Vec::new();
        let mut seen = HashSet::new();
        for row in &open_unbound_rows {
            if seen.insert(row.execution_id.as_str()) {
                unbound_exec_ids.push(row.execution_id.clone());
            }
        }
        let mut untagged_carried = 0usize;
        let mut carried_identities = Vec::new();
        for carried in &open_unbound_carried {
            carried_identities.push((carried.check.host_turn_ref.clone(), carried.check.sequence));
            if let Some(exec_id) = carried.execution_id.as_deref() {
                if seen.insert(exec_id) {
                    unbound_exec_ids.push(exec_id.to_owned());
                }
            } else {
                untagged_carried += 1;
            }
        }
        let unbound_count = unbound_exec_ids.len() + untagged_carried;
        let has_matching_collision_retained = proven_turn_generation.is_none()
            && codex_has_matching_collision_retained(
                inner,
                index,
                session,
                runtime,
                key,
                command,
                item_cwd_key.as_deref(),
                Some(reply_path),
            );
        if unbound_count >= 2 || (unbound_count == 1 && has_matching_collision_retained) {
            return OrdinaryEarlierDecision::Collision {
                competing_execution_ids: unbound_exec_ids,
                competing_carried_identities: carried_identities,
            };
        }
        if unbound_count == 1 {
            return OrdinaryEarlierDecision::Resolution(
                CodexEarlierLocatorResolution::UnboundLocator {
                    execution_id: unbound_exec_ids.into_iter().next(),
                    locator_key: reply_path_key,
                },
            );
        }
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    // For keys involving selected ownership, an unmatched RUN locator cannot
    // identify which execution produced it when open and already-settled
    // executions collide on this item ID. Apply the same uniqueness invariant
    // as outputless mirrors while preserving the ordinary-only fallback, and
    // refuse to assign an unmatched RUN locator to an execution already bound
    // to a different run directory.
    let resolved_exec_id = match resolve_codex_earlier_no_locator_locked(
        inner,
        index,
        session,
        runtime,
        exclude_generation,
        confirmed_earlier_ordinary_generation,
        false,
        key,
        item,
        CodexEventTurnFence::Untagged,
        true,
        earlier_rows,
    ) {
        OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp) => {
            return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
        }
        OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::NoLocator) => None,
        OrdinaryEarlierDecision::Resolution(
            CodexEarlierLocatorResolution::MatchedUniqueNoLocator { execution_id },
        ) => execution_id,
        other => return other,
    };
    if let Some(exec_id) = resolved_exec_id.as_deref()
        && codex_execution_bound_to_other_directory(inner, session, exec_id, &reply_path_key)
    {
        return OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp);
    }
    let has_unbound_open_earlier = earlier_rows.iter().any(|row| {
        resolved_exec_id
            .as_deref()
            .is_none_or(|exec_id| row.execution_id == exec_id)
            && row.summary.ended_at.is_none()
            && !codex_execution_bound_to_other_directory(
                inner,
                session,
                &row.execution_id,
                &reply_path_key,
            )
    });
    let has_unbound_open_carried =
        inner.sessions[index]
            .engram
            .carried_checks
            .iter()
            .any(|carried| {
                carried.ends_by_report
                    && carried.check.key == key
                    && carried.check.end.is_none()
                    && carried.run_directory.is_none()
                    && resolved_exec_id.as_deref().is_none_or(|exec_id| {
                        carried
                            .execution_id
                            .as_deref()
                            .is_none_or(|carried_exec| carried_exec == exec_id)
                    })
                    && carried.execution_id.as_deref().is_none_or(|carried_exec| {
                        !codex_execution_bound_to_other_directory(
                            inner,
                            session,
                            carried_exec,
                            &reply_path_key,
                        )
                    })
            });
    if has_unbound_open_earlier || has_unbound_open_carried {
        OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::UnboundLocator {
            execution_id: resolved_exec_id,
            locator_key: reply_path_key,
        })
    } else {
        OrdinaryEarlierDecision::Resolution(CodexEarlierLocatorResolution::DropNoOp)
    }
}

impl AppState {
    pub(crate) fn mark_codex_provider_terminal_consumed_if_observed(
        &self,
        session_id: &str,
        runtime: &RuntimeToken,
        turn_generation: Option<u64>,
        key: &str,
        explicit_execution_id: Option<&str>,
        declined_abandoned: bool,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        let execution_id = if let Some(explicit) = explicit_execution_id {
            explicit.to_owned()
        } else if let Some(turn_gen) = turn_generation {
            let provenance = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: turn_gen,
            };
            test_run_command_execution_id(&inner.sessions[index], &provenance, key)
        } else {
            return;
        };
        if inner.test_run_observations.contains_key(&execution_id) {
            inner.sessions[index]
                .engram
                .mark_codex_terminal_consumed_with_declined(&execution_id, declined_abandoned);
        }
    }

    pub(crate) fn has_consumed_codex_terminal_for_turn(
        &self,
        session_id: &str,
        runtime: &RuntimeToken,
        turn_generation: Option<u64>,
        key: &str,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        let record = &inner.sessions[index];
        let effective_gen = turn_generation.unwrap_or(record.active_turn_generation);
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation: effective_gen,
        };
        let execution_id = test_run_command_execution_id(record, &provenance, key);
        record.engram.has_consumed_codex_terminal(&execution_id)
    }

    pub(crate) fn note_codex_turn_and_command_cwd(
        &self,
        session_id: &str,
        runtime: &RuntimeToken,
        turn_generation: u64,
        turn_id: Option<&str>,
        item_key: Option<&str>,
        item_cwd: Option<&str>,
    ) {
        let cwd_key = codex_guarded_provider_cwd_key(item_cwd);
        if turn_id.is_none() && !(item_key.is_some() && cwd_key.is_some()) {
            return;
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        if inner.sessions[index].runtime.runtime_token().as_ref() != Some(runtime) {
            return;
        }
        if let Some(tid) = turn_id {
            inner.sessions[index]
                .engram
                .note_codex_turn_generation(runtime, tid, turn_generation);
        }
        if let (Some(key), Some(cwd_key)) = (item_key, cwd_key) {
            let provenance = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation,
            };
            let exec_id = test_run_command_execution_id(&inner.sessions[index], &provenance, key);
            inner.sessions[index]
                .engram
                .note_codex_execution_cwd(runtime, &exec_id, cwd_key);
        }
    }

    /// Returns `true` when `turn_id` is already recorded in this runtime's
    /// bounded `codex_turn_generations` cache for a generation other than
    /// `current_generation` (or for any generation when `current_generation`
    /// is `None`).
    pub(crate) fn codex_turn_id_known_earlier_generation(
        &self,
        session_id: &str,
        runtime: &RuntimeToken,
        turn_id: &str,
        current_generation: Option<u64>,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        if inner.sessions[index].runtime.runtime_token().as_ref() != Some(runtime) {
            return false;
        }
        inner.sessions[index]
            .engram
            .codex_turn_generation(runtime, turn_id)
            .is_some_and(|recorded_gen| Some(recorded_gen) != current_generation)
    }

    /// Returns `true` when `key` already has an earlier-generation observation,
    /// open carried check, or collision-retained running-test marker on this
    /// session and runtime (excluding `generation`).
    pub(crate) fn codex_item_key_reused_across_generations(
        &self,
        session_id: &str,
        runtime: &RuntimeToken,
        key: &str,
        generation: u64,
    ) -> bool {
        if self.codex_launcher_has_other_generation(session_id, runtime, key, generation) {
            return true;
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        if inner.sessions[index].runtime.runtime_token().as_ref() != Some(runtime) {
            return false;
        }
        let engram = &inner.sessions[index].engram;
        let current_provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation: generation,
        };
        let current_exec_id =
            test_run_command_execution_id(&inner.sessions[index], &current_provenance, key);
        engram.carried_checks.iter().any(|carried| {
            carried.ends_by_report
                && carried.check.key == key
                && carried.check.end.is_none()
                && carried.execution_id.as_deref() != Some(current_exec_id.as_str())
        }) || engram.running_codex_tests.iter().any(|running| {
            running.key == key
                && running.runtime == *runtime
                && running.execution_id.as_deref() != Some(current_exec_id.as_str())
        })
    }

    /// Shared provider-end eligibility predicate for closed-queue handoff and
    /// contradictory closed-turn settlement. Excludes executions whose provider
    /// terminal was already consumed or collision-retained, and returns `true`
    /// when `exec_id` still awaits provider completion in `test_run_observations`,
    /// `carried_checks`, `pending_launcher_outputs`, or `running_codex_tests`.
    pub(crate) fn codex_execution_awaits_provider_end_locked(
        inner: &StateInner,
        index: usize,
        runtime: &RuntimeToken,
        key: &str,
        exec_id: &str,
    ) -> bool {
        let record = &inner.sessions[index];
        if record.engram.has_consumed_codex_terminal(exec_id)
            || record.engram.is_collision_retained_codex_execution(exec_id)
        {
            return false;
        }
        if inner
            .test_run_observations
            .get(exec_id)
            .is_some_and(|row| row.summary.ended_at.is_none())
        {
            return true;
        }
        if record.engram.carried_checks.iter().any(|carried| {
            carried.ends_by_report
                && carried.check.key == key
                && carried.check.end.is_none()
                && carried.execution_id.as_deref() == Some(exec_id)
        }) {
            return true;
        }
        if record.pending_launcher_outputs.contains_key(exec_id) {
            return true;
        }
        record.engram.running_codex_tests.iter().any(|running| {
            running.key == key
                && running.runtime == *runtime
                && running.execution_id.as_deref() == Some(exec_id)
        })
    }

    /// Returns `true` when `(session_id, thread, runtime, key, generation)`
    /// still has an unconsumed, non-collision-retained execution awaiting
    /// provider completion. This qualifies a closed queue for consideration
    /// without assigning terminal ownership on its own.
    pub(crate) fn codex_has_open_execution_for_key_generation(
        &self,
        session_id: &str,
        thread: &str,
        runtime: &RuntimeToken,
        key: &str,
        generation: u64,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        let record = &inner.sessions[index];
        if !record.runtime.matches_runtime_token(runtime)
            || record
                .external_session_id
                .as_deref()
                .is_some_and(|ext| ext != thread)
        {
            return false;
        }
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation: generation,
        };
        let exec_id = test_run_command_execution_id(record, &provenance, key);
        Self::codex_execution_awaits_provider_end_locked(&inner, index, runtime, key, &exec_id)
    }

    pub(crate) fn codex_item_key_involves_selected_locked(
        inner: &StateInner,
        index: usize,
        session_id: &str,
        runtime: &RuntimeToken,
        key: &str,
    ) -> bool {
        if inner.sessions[index].runtime.runtime_token().as_ref() != Some(runtime) {
            return true;
        }
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation: 0,
        };
        let runtime_identity = test_run_runtime_identity(&inner.sessions[index], &provenance);
        let tool = sha256_hex(key.as_bytes());
        if runtime_tool_observations(inner, session_id, runtime_identity, tool)
            .into_iter()
            .any(|row| codex_row_is_selected(inner, session_id, row))
        {
            return true;
        }
        let engram = &inner.sessions[index].engram;
        engram.carried_checks.iter().any(|carried| {
            carried.ends_by_report
                && carried.check.key == key
                && carried.check.end.is_none()
                && is_selected_check_command(&carried.check.command)
        }) || engram.active_turn_checks.iter().any(|check| {
            check.key == key && check.end.is_none() && is_selected_check_command(&check.command)
        })
    }

    /// Checks whether active or retained candidate state on `key` for this
    /// session and runtime involves selected ownership. Uncertainty (missing
    /// session or mismatched runtime) fails closed by returning `true` so
    /// chunked >256 KiB aggregate scanning never expands beyond confirmed pure
    /// ordinary routing.
    pub(crate) fn codex_item_key_involves_selected(
        &self,
        session_id: &str,
        runtime: &RuntimeToken,
        key: &str,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return true;
        };
        Self::codex_item_key_involves_selected_locked(&inner, index, session_id, runtime, key)
    }

    /// Resolves a uniquely proven, already-bound earlier ordinary execution
    /// for the rejected-handoff / overflow fallback in
    /// `replay_codex_launch_frames`. Requires pre-existing exact `RUN`
    /// directory ownership on the same session, thread, runtime, and item key
    /// before this frame, excluding both `source_generation` and any active
    /// successor `active_generation`. Never admits `UnboundLocator`, never
    /// Resolves a unique, already pre-bound earlier ordinary execution (or
    /// clears a proven collision-retained overlap marker for an exact literal
    /// `RUN <dir>` terminal under the same `StateInner` lock) when a deferred
    /// terminal fails tag proof on its current request. Never creates new
    /// bindings from this frame, never accepts `results:` alone for collision
    /// marker cleanup, and leaves markers untouched on any ambiguity.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_bound_ordinary_earlier_fallback_target(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        thread_id: &str,
        source_generation: Option<u64>,
        handoff_source_generation: Option<u64>,
        active_generation: Option<u64>,
        event_turn_id: Option<&str>,
        tag_known_earlier: bool,
        key: &str,
        item: &Value,
        reply_path: &FsPath,
        reply_saw_run: bool,
        exceeded_base_limit: bool,
        launch_calls: &CodexLaunchCalls,
    ) -> Option<BoundOrdinaryEarlierFallbackOutcome> {
        let command = item.get("command").and_then(Value::as_str)?;
        if is_selected_codex_launcher_command(command)
            || !codex_command_is_test_launcher(Some(command))
        {
            return None;
        }
        let reply_run_id = reply_path.file_name().and_then(|name| name.to_str())?;
        let reply_path_key = test_run_path_key(&reply_path.to_string_lossy());
        if launch_calls.has_handled_earlier_terminal(key, &reply_path_key) {
            return None;
        }
        let item_cwd_key = codex_guarded_provider_cwd_key(item.get("cwd").and_then(Value::as_str));
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session)?;
        let record = &inner.sessions[index];
        if !record.runtime.matches_runtime_token(runtime) {
            return None;
        }
        if record
            .external_session_id
            .as_deref()
            .is_some_and(|ext| ext != thread_id)
        {
            return None;
        }
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation: source_generation.unwrap_or(0),
        };
        let runtime_identity = test_run_runtime_identity(record, &provenance);
        let tool = sha256_hex(key.as_bytes());
        let is_excluded_generation = |turn_gen: u64| {
            source_generation == Some(turn_gen)
                || handoff_source_generation == Some(turn_gen)
                || active_generation == Some(turn_gen)
        };
        let mut excluded_rows = Vec::new();
        let mut earlier_rows = Vec::new();
        for row in
            runtime_tool_observations(&inner, session, runtime_identity.clone(), tool.clone())
        {
            if is_excluded_generation(row.turn_generation) {
                excluded_rows.push(row);
            } else {
                earlier_rows.push(row);
            }
        }
        let involves_selected = excluded_rows
            .iter()
            .chain(earlier_rows.iter())
            .any(|row| codex_row_is_selected(&inner, session, row))
            || record.engram.carried_checks.iter().any(|carried| {
                carried.ends_by_report
                    && carried.check.key == key
                    && carried.check.end.is_none()
                    && is_selected_check_command(&carried.check.command)
            })
            || record.engram.active_turn_checks.iter().any(|check| {
                check.key == key && check.end.is_none() && is_selected_check_command(&check.command)
            });
        if exceeded_base_limit && involves_selected {
            return None;
        }
        let source_exec_id = source_generation.map(|turn_gen| {
            let prov = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: turn_gen,
            };
            test_run_command_execution_id(record, &prov, key)
        });
        let handoff_source_exec_id = handoff_source_generation.map(|turn_gen| {
            let prov = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: turn_gen,
            };
            test_run_command_execution_id(record, &prov, key)
        });
        let active_exec_id = active_generation.map(|turn_gen| {
            let prov = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: turn_gen,
            };
            test_run_command_execution_id(record, &prov, key)
        });
        let registration = find_test_run_registration(&inner, reply_run_id);
        if let Some(reg) = registration {
            if reg.initiating_session_id != session
                || !codex_collision_run_dir_matches(FsPath::new(&reg.run_directory), reply_path)
                || matches!(
                    reg.causal_binding.as_ref(),
                    Some(TestRunCausalBinding::SelectedLaunch { .. })
                )
            {
                return None;
            }
            if let Some(binding) = reg.causal_binding.as_ref()
                && (source_exec_id.as_deref() == Some(binding.execution_id())
                    || handoff_source_exec_id.as_deref() == Some(binding.execution_id())
                    || active_exec_id.as_deref() == Some(binding.execution_id()))
            {
                return None;
            }
        }
        // Reject if any observation outside this session/runtime/key/earlier
        // scope already owns this run artifact.
        let artifact_belongs_elsewhere = |row: &TestRunCommandObservation| {
            let same_artifact = row.artifact.as_ref().is_some_and(|artifact| {
                artifact.run_id == reply_run_id
                    && (codex_collision_run_dir_matches(
                        FsPath::new(&artifact.run_directory),
                        reply_path,
                    ) || test_run_path_key(&artifact.run_directory) == reply_path_key)
            });
            same_artifact
                && (row.summary.owner_session_id.as_deref() != Some(session)
                    || row.runtime_identity != runtime_identity
                    || row.tool_identity != tool
                    || is_excluded_generation(row.turn_generation))
        };
        if inner
            .test_run_observations
            .index()
            .artifact_run(reply_run_id)
            .filter_map(|obs_id| inner.test_run_observations.get(obs_id))
            .inspect(|_| {
                #[cfg(test)]
                CODEX_REUSED_TERMINAL_OBSERVATION_VISITS.with(|count| count.set(count.get() + 1));
            })
            .any(artifact_belongs_elsewhere)
            || inner
                .test_run_compacted
                .index()
                .artifact_run(reply_run_id)
                .filter_map(|run_key| inner.test_run_compacted.get(run_key))
                .flat_map(|compacted| compacted.observations.iter())
                .inspect(|_| {
                    #[cfg(test)]
                    CODEX_REUSED_TERMINAL_OBSERVATION_VISITS
                        .with(|count| count.set(count.get() + 1));
                })
                .any(artifact_belongs_elsewhere)
        {
            return None;
        }
        let row_prebound_to_reply = |row: &TestRunCommandObservation| {
            row.artifact.as_ref().is_some_and(|artifact| {
                artifact.run_id == reply_run_id
                    && codex_collision_run_dir_matches(
                        FsPath::new(&artifact.run_directory),
                        reply_path,
                    )
            }) || registration.is_some_and(|reg| {
                reg.initiating_session_id == session
                    && codex_collision_run_dir_matches(FsPath::new(&reg.run_directory), reply_path)
                    && reg
                        .causal_binding
                        .as_ref()
                        .is_some_and(|binding| binding.execution_id() == row.execution_id)
            }) || record.engram.carried_checks.iter().any(|carried| {
                carried.ends_by_report
                    && carried.check.key == key
                    && carried.check.end.is_none()
                    && carried.execution_id.as_deref() == Some(row.execution_id.as_str())
                    && carried
                        .run_directory
                        .as_deref()
                        .is_some_and(|dir| codex_collision_run_dir_matches(dir, reply_path))
            })
        };
        if excluded_rows.iter().any(|row| row_prebound_to_reply(row)) {
            return None;
        }
        let bound_earlier: Vec<&TestRunCommandObservation> = earlier_rows
            .iter()
            .copied()
            .filter(|row| row_prebound_to_reply(row))
            .collect();
        let [target_row] = bound_earlier.as_slice() else {
            return None;
        };
        if earlier_rows.iter().any(|row| {
            row.execution_id != target_row.execution_id
                && row.artifact.as_ref().is_some_and(|artifact| {
                    artifact.run_id == reply_run_id
                        && codex_collision_run_dir_matches(
                            FsPath::new(&artifact.run_directory),
                            reply_path,
                        )
                })
        }) {
            return None;
        }
        if let Some(binding) = registration.and_then(|reg| reg.causal_binding.as_ref())
            && binding.execution_id() != target_row.execution_id
        {
            return None;
        }
        let is_collision_retained = record
            .engram
            .is_collision_retained_codex_execution(&target_row.execution_id);
        if codex_row_is_selected(&inner, session, target_row)
            || !EngramHost::reported_command_matches_observation(command, target_row)
            || !codex_provider_cwd_matches_execution(
                &inner,
                index,
                runtime,
                item_cwd_key.as_deref(),
                Some(&target_row.execution_id),
            )
            || record
                .pending_launcher_outputs
                .get(&target_row.execution_id)
                .map(|output| output.owner)
                == Some(crate::test_run::LauncherOutputOwner::CodexItem)
        {
            return None;
        }
        // Reject internal contradictions where the matched row is also bound
        // to another run directory.
        if target_row.artifact.as_ref().is_some_and(|artifact| {
            artifact.run_id != reply_run_id
                || !codex_collision_run_dir_matches(
                    FsPath::new(&artifact.run_directory),
                    reply_path,
                )
        }) || execution_registrations(&inner, &target_row.execution_id)
            .into_iter()
            .any(|reg| {
                reg.initiating_session_id == session
                    && reg
                        .causal_binding
                        .as_ref()
                        .is_some_and(|binding| binding.execution_id() == target_row.execution_id)
                    && !codex_collision_run_dir_matches(FsPath::new(&reg.run_directory), reply_path)
            })
        {
            return None;
        }
        // Check turn-tag consistency against the bounded turn-generation cache.
        if let Some(tid) = event_turn_id {
            match record.engram.codex_turn_generation(runtime, tid) {
                Some(known_gen) if known_gen != target_row.turn_generation => return None,
                Some(_) => {}
                None if tag_known_earlier
                    || record
                        .engram
                        .has_codex_turn_id_for_generation(runtime, target_row.turn_generation) =>
                {
                    return None;
                }
                None => {}
            }
        }
        if target_row.turn_generation == record.active_turn_generation
            && record
                .engram
                .active_turn_checks
                .iter()
                .any(|check| check.key == key && check.end.is_none())
        {
            return None;
        }
        if is_collision_retained {
            if involves_selected || !reply_saw_run {
                return None;
            }
            let any_pending_earlier = earlier_rows.iter().any(|row| {
                row_prebound_to_reply(row)
                    && codex_earlier_row_needs_provider_end(
                        record,
                        row,
                        key,
                        &reply_path_key,
                        Some(reply_path),
                    )
            });
            let any_matched_carried = record.engram.carried_checks.iter().any(|carried| {
                carried.ends_by_report
                    && carried.check.key == key
                    && carried.check.end.is_none()
                    && EngramHost::reported_command_matches_carried(command, carried)
                    && carried
                        .run_directory
                        .as_deref()
                        .is_some_and(|dir| codex_collision_run_dir_matches(dir, reply_path))
            });
            if any_pending_earlier || any_matched_carried {
                return None;
            }
            let target_exec_id = target_row.execution_id.clone();
            let matched_exec_id = codex_collision_retained_matches_reply(
                &inner,
                index,
                session,
                runtime,
                active_generation.or(source_generation),
                None,
                key,
                Some(command),
                reply_run_id,
                reply_path,
            );
            if matched_exec_id.as_deref() != Some(target_exec_id.as_str()) {
                return None;
            }
            if Self::clear_collision_retained_codex_marker_locked(
                &mut inner,
                index,
                runtime,
                key,
                &target_exec_id,
            ) {
                return Some(
                    BoundOrdinaryEarlierFallbackOutcome::ExactCollisionMarkerCleared {
                        locator_key: reply_path_key,
                    },
                );
            }
            return None;
        }
        if !codex_earlier_row_needs_provider_end(
            record,
            target_row,
            key,
            &reply_path_key,
            Some(reply_path),
        ) {
            return None;
        }
        let mut matched_bound_carried = 0usize;
        for carried in &record.engram.carried_checks {
            if !carried.ends_by_report || carried.check.key != key || carried.check.end.is_some() {
                continue;
            }
            let same_exec =
                carried.execution_id.as_deref() == Some(target_row.execution_id.as_str());
            if same_exec {
                if is_selected_check_command(&carried.check.command)
                    || !EngramHost::reported_command_matches_carried(command, carried)
                {
                    return None;
                }
                if let Some(dir) = carried.run_directory.as_deref() {
                    if !codex_collision_run_dir_matches(dir, reply_path) {
                        return None;
                    }
                    matched_bound_carried += 1;
                }
            } else if carried.run_directory.as_deref().is_some_and(|dir| {
                codex_collision_run_dir_matches(dir, reply_path)
                    || test_run_path_key(&dir.to_string_lossy()) == reply_path_key
            }) {
                // Another or untagged open carried check claims the same path key.
                return None;
            }
        }
        if matched_bound_carried > 1
            || (!inner
                .test_run_observations
                .contains_key(&target_row.execution_id)
                && matched_bound_carried == 0)
        {
            return None;
        }
        Some(BoundOrdinaryEarlierFallbackOutcome::Settle(
            BoundOrdinaryEarlierTarget {
                execution_id: target_row.execution_id.clone(),
                target_generation: target_row.turn_generation,
                carried_run_dir_key: (matched_bound_carried == 1).then_some(reply_path_key.clone()),
                locator_key: reply_path_key,
            },
        ))
    }

    /// Resolves an optional locator-proven earlier observation / carried run
    /// directory when a terminal is excluded from the current generation
    /// (explicit earlier turn tag or active-call mismatch) or arrives while
    /// the session is idle (`exclude_generation: None`). Keeps a known settled
    /// or nonmatching locator distinct from a frame with no locator so
    /// duplicates never downgrade to a wildcard filter, and atomically settles
    /// pure-ordinary collisions or clears proven collision-retained markers
    /// under the same `StateInner` lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_codex_earlier_locator_target(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        exclude_generation: Option<u64>,
        event_turn_id: Option<&str>,
        current_call_is_selected: bool,
        key: &str,
        item: &Value,
        launch_calls: &CodexLaunchCalls,
    ) -> CodexEarlierLocatorResolution {
        let item_command = item.get("command").and_then(Value::as_str);
        let reply_status = if let Some(override_status) = launch_calls.replaying_reply_locator() {
            override_status.clone()
        } else if codex_command_is_test_launcher(item_command) {
            let allow_large_ordinary = !current_call_is_selected
                && !item_command.is_some_and(is_selected_codex_launcher_command)
                && !self.codex_item_key_involves_selected(session, runtime, key);
            codex_reply_locator_status_for(item, allow_large_ordinary)
        } else {
            CodexReplyLocator::Absent
        };
        let reply_is_contradictory = matches!(reply_status, CodexReplyLocator::Contradictory);
        let reply_exceeded_base_limit = matches!(
            reply_status,
            CodexReplyLocator::Parsed {
                exceeded_base_limit: true,
                ..
            }
        );
        let raw_reply_identity = match &reply_status {
            CodexReplyLocator::Parsed { path, saw_run, .. } => path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|run_id| {
                    (
                        run_id,
                        path.as_path(),
                        test_run_path_key(&path.to_string_lossy()),
                        *saw_run,
                    )
                }),
            CodexReplyLocator::Absent
            | CodexReplyLocator::OverflowedIndentedLocator
            | CodexReplyLocator::Contradictory => None,
        };
        let mut pending_outputs = Vec::new();
        let resolution = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session) else {
                return CodexEarlierLocatorResolution::DropNoOp;
            };
            let provenance = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: exclude_generation.unwrap_or(0),
            };
            let runtime_identity = test_run_runtime_identity(&inner.sessions[index], &provenance);
            let tool = sha256_hex(key.as_bytes());
            let mut current_rows = Vec::new();
            let mut earlier_rows = Vec::new();
            for row in runtime_tool_observations(&inner, session, runtime_identity, tool) {
                if exclude_generation.is_some_and(|excluded| row.turn_generation == excluded) {
                    current_rows.push(row);
                } else {
                    earlier_rows.push(row);
                }
            }
            let current_involves_selected = current_call_is_selected
                || current_rows
                    .iter()
                    .any(|row| codex_row_is_selected(&inner, session, row));
            let involves_selected = current_involves_selected
                || item_command.is_some_and(is_selected_codex_launcher_command)
                || earlier_rows
                    .iter()
                    .any(|row| codex_row_is_selected(&inner, session, row))
                || inner.sessions[index]
                    .engram
                    .carried_checks
                    .iter()
                    .any(|carried| {
                        carried.ends_by_report
                            && carried.check.key == key
                            && carried.check.end.is_none()
                            && is_selected_check_command(&carried.check.command)
                    });
            let reply_identity = if involves_selected && reply_exceeded_base_limit {
                None
            } else {
                raw_reply_identity
            };
            let native_event_turn_generation = event_turn_id.and_then(|tid| {
                inner.sessions[index]
                    .engram
                    .codex_turn_generation(runtime, tid)
            });
            let item_is_selected = item_command.is_some_and(is_selected_codex_launcher_command);
            let confirmed_earlier_ordinary_generation = match (
                launch_calls.replaying_closed_ordinary_generation(),
                native_event_turn_generation,
            ) {
                (Some(replay_gen), Some(tag_gen)) if replay_gen != tag_gen => {
                    ConfirmedEarlierOrdinaryGen::Conflicting
                }
                (Some(_), None) if event_turn_id.is_some() => {
                    ConfirmedEarlierOrdinaryGen::Conflicting
                }
                (Some(replay_gen), _) => ConfirmedEarlierOrdinaryGen::Confirmed(replay_gen),
                (None, Some(tag_gen)) => {
                    if item_is_selected {
                        ConfirmedEarlierOrdinaryGen::None
                    } else {
                        ConfirmedEarlierOrdinaryGen::Confirmed(tag_gen)
                    }
                }
                (None, None) => {
                    if event_turn_id.is_some() && !item_is_selected {
                        ConfirmedEarlierOrdinaryGen::UnknownTagged
                    } else {
                        ConfirmedEarlierOrdinaryGen::None
                    }
                }
            };
            let turn_fence = if involves_selected {
                CodexEventTurnFence::Untagged
            } else {
                match (event_turn_id, native_event_turn_generation) {
                    (None, _) => CodexEventTurnFence::Untagged,
                    (Some(_), Some(turn_gen)) => CodexEventTurnFence::KnownGeneration(turn_gen),
                    (Some(_), None) => CodexEventTurnFence::UnknownTagged,
                }
            };
            let proven_turn_generation = turn_fence.known_generation();
            if !involves_selected && reply_is_contradictory {
                if let Some(turn_gen) = proven_turn_generation
                    && exclude_generation != Some(turn_gen)
                    && let Some(command) = item_command
                {
                    let provenance = EngramObservationProvenance::Runtime {
                        token: runtime.clone(),
                        turn_generation: turn_gen,
                    };
                    let exec_id =
                        test_run_command_execution_id(&inner.sessions[index], &provenance, key);
                    let item_cwd_key =
                        codex_guarded_provider_cwd_key(item.get("cwd").and_then(Value::as_str));
                    let matches_earlier = earlier_rows.iter().any(|row| {
                        row.execution_id == exec_id
                            && row.turn_generation == turn_gen
                            && !row.selected_launch
                            && EngramHost::reported_command_matches_observation(command, row)
                    }) && codex_provider_cwd_matches_execution(
                        &inner,
                        index,
                        runtime,
                        item_cwd_key.as_deref(),
                        Some(&exec_id),
                    ) && Self::codex_execution_awaits_provider_end_locked(
                        &inner, index, runtime, key, &exec_id,
                    );
                    if matches_earlier {
                        return CodexEarlierLocatorResolution::ContradictoryProvenEarlier {
                            turn_generation: turn_gen,
                        };
                    }
                }
                return CodexEarlierLocatorResolution::DropNoOp;
            }
            if let Some((reply_run_id, reply_path, reply_path_key, reply_saw_run)) = reply_identity
            {
                let dir_matches_reply = |stored: &FsPath| {
                    if involves_selected {
                        test_run_path_key(&stored.to_string_lossy()) == reply_path_key
                    } else {
                        codex_collision_run_dir_matches(stored, reply_path)
                    }
                };
                // Check exact literal bound `RUN <dir>` cleanup for a collision-retained
                // execution BEFORE `has_handled_earlier_terminal` / `AlreadyHandled`.
                let row_matches_reply = |row: &&TestRunCommandObservation| {
                    item_command.is_some_and(|cmd| {
                        EngramHost::reported_command_matches_observation(cmd, row)
                    }) && (row.artifact.as_ref().is_some_and(|artifact| {
                        artifact.run_id == reply_run_id
                            && dir_matches_reply(FsPath::new(&artifact.run_directory))
                    }) || find_test_run_registration(&inner, reply_run_id).is_some_and(
                        |registration| {
                            registration.initiating_session_id == session
                                && dir_matches_reply(FsPath::new(&registration.run_directory))
                                && registration.causal_binding.as_ref().is_some_and(|binding| {
                                    binding.execution_id() == row.execution_id
                                })
                        },
                    ))
                };
                if !involves_selected && reply_saw_run {
                    let current_matches = current_rows.iter().any(row_matches_reply);
                    let any_pending_earlier = earlier_rows.iter().any(|row| {
                        row_matches_reply(row)
                            && codex_earlier_row_needs_provider_end(
                                &inner.sessions[index],
                                row,
                                key,
                                &reply_path_key,
                                Some(reply_path),
                            )
                    });
                    let any_matched_carried = inner.sessions[index]
                        .engram
                        .carried_checks
                        .iter()
                        .any(|carried| {
                            carried.ends_by_report
                                && carried.check.key == key
                                && carried.check.end.is_none()
                                && item_command.is_some_and(|cmd| {
                                    EngramHost::reported_command_matches_carried(cmd, carried)
                                })
                                && carried
                                    .run_directory
                                    .as_deref()
                                    .is_some_and(&dir_matches_reply)
                        });
                    if !current_matches
                        && !any_pending_earlier
                        && !any_matched_carried
                        && let Some(exec_id) = codex_collision_retained_matches_reply(
                            &inner,
                            index,
                            session,
                            runtime,
                            exclude_generation,
                            proven_turn_generation,
                            key,
                            item_command,
                            reply_run_id,
                            reply_path,
                        )
                    {
                        if Self::clear_collision_retained_codex_marker_locked(
                            &mut inner, index, runtime, key, &exec_id,
                        ) {
                            return CodexEarlierLocatorResolution::ExactCollisionMarkerCleared {
                                locator_key: reply_path_key,
                            };
                        }
                        return CodexEarlierLocatorResolution::DropNoOp;
                    }
                }
                // Preserve base ordering (`has_handled_earlier_terminal` before
                // `current_rows` check) for all non-cleanup paths, including selected.
                if launch_calls.has_handled_earlier_terminal(key, &reply_path_key) {
                    return CodexEarlierLocatorResolution::AlreadyHandledEarlier;
                }
                if current_rows.iter().any(row_matches_reply) {
                    return CodexEarlierLocatorResolution::DropNoOp;
                }
                let scoped_earlier: Vec<&TestRunCommandObservation> = earlier_rows
                    .iter()
                    .copied()
                    .filter(|row| {
                        proven_turn_generation
                            .is_none_or(|turn_gen| row.turn_generation == turn_gen)
                    })
                    .collect();
                let matched_earlier: Vec<&TestRunCommandObservation> = scoped_earlier
                    .iter()
                    .copied()
                    .filter(|row| row_matches_reply(&row))
                    .collect();
                let (pending_earlier, done_earlier): (Vec<_>, Vec<_>) =
                    matched_earlier.into_iter().partition(|row| {
                        codex_earlier_row_needs_provider_end(
                            &inner.sessions[index],
                            row,
                            key,
                            &reply_path_key,
                            (!involves_selected).then_some(reply_path),
                        )
                    });
                let proven_exec_id = proven_turn_generation.map(|turn_gen| {
                    let prov = EngramObservationProvenance::Runtime {
                        token: runtime.clone(),
                        turn_generation: turn_gen,
                    };
                    test_run_command_execution_id(&inner.sessions[index], &prov, key)
                });
                let matched_carried =
                    inner.sessions[index]
                        .engram
                        .carried_checks
                        .iter()
                        .any(|carried| {
                            carried.ends_by_report
                                && carried.check.key == key
                                && carried.check.end.is_none()
                                && proven_exec_id.as_deref().is_none_or(|expected| {
                                    carried.execution_id.as_deref() == Some(expected)
                                })
                                && item_command.is_some_and(|cmd| {
                                    EngramHost::reported_command_matches_carried(cmd, carried)
                                })
                                && carried
                                    .run_directory
                                    .as_deref()
                                    .is_some_and(&dir_matches_reply)
                        });
                if pending_earlier.len() > 1 {
                    return CodexEarlierLocatorResolution::DropNoOp;
                }
                if !pending_earlier.is_empty() || matched_carried {
                    if !done_earlier.is_empty() {
                        return CodexEarlierLocatorResolution::DropNoOp;
                    }
                    return CodexEarlierLocatorResolution::MatchedOpen {
                        execution_id: pending_earlier.first().map(|row| row.execution_id.clone()),
                        carried_run_dir_key: matched_carried.then_some(reply_path_key.clone()),
                        locator_key: reply_path_key,
                    };
                }
                if !done_earlier.is_empty() {
                    return CodexEarlierLocatorResolution::AlreadyHandledEarlier;
                }
                match resolve_codex_earlier_unmatched_locator_locked(
                    &inner,
                    index,
                    session,
                    runtime,
                    exclude_generation,
                    confirmed_earlier_ordinary_generation,
                    key,
                    item,
                    turn_fence,
                    current_involves_selected,
                    reply_run_id,
                    reply_path,
                    reply_path_key,
                    &earlier_rows,
                ) {
                    OrdinaryEarlierDecision::Resolution(res) => res,
                    OrdinaryEarlierDecision::Collision {
                        competing_execution_ids,
                        competing_carried_identities,
                    } => {
                        if let Some(command) = item_command {
                            pending_outputs = self
                                .settle_ambiguous_ordinary_codex_collision_locked(
                                    &mut inner,
                                    index,
                                    session,
                                    runtime,
                                    key,
                                    command,
                                    &competing_execution_ids,
                                    &competing_carried_identities,
                                    None,
                                    true,
                                );
                        }
                        CodexEarlierLocatorResolution::AmbiguousOrdinarySettled
                    }
                }
            } else {
                match resolve_codex_earlier_no_locator_locked(
                    &inner,
                    index,
                    session,
                    runtime,
                    exclude_generation,
                    confirmed_earlier_ordinary_generation,
                    reply_is_contradictory,
                    key,
                    item,
                    turn_fence,
                    current_involves_selected,
                    &earlier_rows,
                ) {
                    OrdinaryEarlierDecision::Resolution(res) => res,
                    OrdinaryEarlierDecision::Collision {
                        competing_execution_ids,
                        competing_carried_identities,
                    } => {
                        if let Some(command) = item_command {
                            pending_outputs = self
                                .settle_ambiguous_ordinary_codex_collision_locked(
                                    &mut inner,
                                    index,
                                    session,
                                    runtime,
                                    key,
                                    command,
                                    &competing_execution_ids,
                                    &competing_carried_identities,
                                    None,
                                    true,
                                );
                        }
                        CodexEarlierLocatorResolution::AmbiguousOrdinarySettled
                    }
                }
            }
        };
        if !pending_outputs.is_empty() {
            self.finish_launcher_outputs(session, pending_outputs);
        }
        resolution
    }

    /// Settles an exact-locator earlier selected FULL terminal before
    /// provisional turn adoption without disturbing Turn B's slot. Returns
    /// `true` when the frame was proven to belong to an earlier generation
    /// (settled once via `MatchedOpen` or skipped via `AlreadyHandledEarlier`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_pre_adoption_earlier_selected_full(
        &self,
        session_id: &str,
        runtime_token: &RuntimeToken,
        method: &str,
        message: &Value,
        key: &str,
        generation: u64,
        session_state: &mut SharedCodexSessionState,
    ) -> bool {
        let item = match method {
            "item/completed" => message.pointer("/params/item"),
            "codex/event/item_completed" => message.pointer("/params/msg/item"),
            _ => None,
        };
        let Some(item) = item else {
            return false;
        };
        if !self.session_matches_runtime_token(session_id, runtime_token) {
            return false;
        }
        let Some(exact_run_key) = codex_reply_exact_run_locator(item)
            .map(|path| test_run_path_key(&path.to_string_lossy()))
        else {
            return false;
        };
        let current_call_is_selected = session_state
            .launch_calls
            .current_call_state(key, Some(generation))
            .1;
        match self.resolve_codex_earlier_locator_target(
            session_id,
            runtime_token,
            Some(generation),
            None,
            current_call_is_selected,
            key,
            item,
            &session_state.launch_calls,
        ) {
            CodexEarlierLocatorResolution::MatchedOpen {
                execution_id,
                carried_run_dir_key,
                locator_key,
            } if locator_key == exact_run_key => {
                let target_filter = CodexReportedEndTarget::ByLocator {
                    allow_unbound_observation: execution_id.is_none()
                        && carried_run_dir_key.is_some(),
                    allow_unbound_carried: execution_id.is_some() && carried_run_dir_key.is_none(),
                    execution_id,
                    carried_run_dir_key,
                    locator_key: locator_key.clone(),
                };
                let outcome = take_shared_codex_late_command_end_excluding(
                    self,
                    session_id,
                    session_state.thread_id.as_deref(),
                    message,
                    item,
                    Some(generation),
                    &target_filter,
                    false,
                    None,
                );
                if outcome.consumed_terminal {
                    session_state
                        .launch_calls
                        .record_handled_earlier_terminal(key, &locator_key);
                }
                true
            }
            CodexEarlierLocatorResolution::AlreadyHandledEarlier => true,
            CodexEarlierLocatorResolution::MatchedOpen { .. }
            | CodexEarlierLocatorResolution::NoLocator
            | CodexEarlierLocatorResolution::MatchedUniqueNoLocator { .. }
            | CodexEarlierLocatorResolution::UnboundLocator { .. }
            | CodexEarlierLocatorResolution::DropNoOp
            | CodexEarlierLocatorResolution::AmbiguousOrdinarySettled
            | CodexEarlierLocatorResolution::ExactCollisionMarkerCleared { .. }
            | CodexEarlierLocatorResolution::ContradictoryProvenEarlier { .. } => false,
        }
    }

    /// Resolves ownership of a turnless or successor-tagged terminal when
    /// Codex reuses an item ID across turns. Keys involving a selected launch
    /// preserve exact selected ownership unchanged; pure ordinary keys resolve
    /// exact bound `RUN <dir>` locators, distinct commands/provider cwds, or settle
    /// indistinguishable collisions atomically under `StateInner` with
    /// collision-retained overlap markers.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn classify_codex_reused_terminal(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: u64,
        key: &str,
        item: &Value,
        stream_status: Option<&CodexStreamLocatorStatus>,
        confirmed_current_turn_tag: bool,
        unconfirmed_turn_tag: bool,
        has_current_call: bool,
        current_call_is_selected: bool,
        already_retired_current: bool,
        launch_calls: &CodexLaunchCalls,
    ) -> CodexReusedTerminalOwnership {
        let stream_locator = match stream_status {
            Some(CodexStreamLocatorStatus::Observed(path)) => Some(path.as_path()),
            None
            | Some(
                CodexStreamLocatorStatus::CleanEmpty
                | CodexStreamLocatorStatus::UnprovenEmpty
                | CodexStreamLocatorStatus::Contradictory,
            ) => None,
        };
        let item_command = item.get("command").and_then(Value::as_str);
        let reply_status = if let Some(override_status) = launch_calls.replaying_reply_locator() {
            override_status.clone()
        } else if codex_command_is_test_launcher(item_command) {
            let allow_large_ordinary = !current_call_is_selected
                && !item_command.is_some_and(is_selected_codex_launcher_command)
                && !self.codex_item_key_involves_selected(session, runtime, key);
            codex_reply_locator_status_for(item, allow_large_ordinary)
        } else {
            CodexReplyLocator::Absent
        };
        let reply_exceeded_base_limit = matches!(
            reply_status,
            CodexReplyLocator::Parsed {
                exceeded_base_limit: true,
                ..
            }
        );
        let reply_identity_with_run = match &reply_status {
            CodexReplyLocator::Parsed { path, saw_run, .. } => path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|run_id| {
                    (
                        run_id,
                        path.as_path(),
                        test_run_path_key(&path.to_string_lossy()),
                        *saw_run,
                    )
                }),
            CodexReplyLocator::Absent
            | CodexReplyLocator::OverflowedIndentedLocator
            | CodexReplyLocator::Contradictory => None,
        };
        let raw_reply_identity = reply_identity_with_run
            .as_ref()
            .map(|(run_id, path, path_key, _)| (*run_id, *path, path_key.clone()));
        let stream_path_key = stream_locator.map(|path| test_run_path_key(&path.to_string_lossy()));

        let mut pending_outputs = Vec::new();
        let ownership = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session) else {
                return CodexReusedTerminalOwnership::Unambiguous;
            };
            let provenance = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: generation,
            };
            let runtime_identity = test_run_runtime_identity(&inner.sessions[index], &provenance);
            let tool = sha256_hex(key.as_bytes());
            let mut current_rows = Vec::new();
            let mut earlier_rows = Vec::new();
            for row in runtime_tool_observations(&inner, session, runtime_identity, tool) {
                if row.turn_generation == generation {
                    current_rows.push(row);
                } else {
                    earlier_rows.push(row);
                }
            }
            let has_open_carried =
                inner.sessions[index]
                    .engram
                    .carried_checks
                    .iter()
                    .any(|carried| {
                        carried.ends_by_report
                            && carried.check.key == key
                            && carried.check.end.is_none()
                    });
            let has_collision_retained = inner.sessions[index]
                .engram
                .running_codex_tests
                .iter()
                .any(|running| {
                    running.key == key
                        && running.runtime == *runtime
                        && running.execution_id.as_deref().is_some_and(|exec_id| {
                            inner.sessions[index]
                                .engram
                                .is_collision_retained_codex_execution(exec_id)
                        })
                });
            let has_any_earlier =
                has_open_carried || !earlier_rows.is_empty() || has_collision_retained;
            if !has_any_earlier {
                return CodexReusedTerminalOwnership::Unambiguous;
            }
            let item_is_selected = item
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(is_selected_codex_launcher_command);
            let row_is_selected =
                |row: &&TestRunCommandObservation| codex_row_is_selected(&inner, session, row);
            let carried_is_selected =
                inner.sessions[index]
                    .engram
                    .carried_checks
                    .iter()
                    .any(|carried| {
                        carried.ends_by_report
                            && carried.check.key == key
                            && carried.check.end.is_none()
                            && is_selected_check_command(&carried.check.command)
                    });
            let current_is_selected = current_call_is_selected
                || item_is_selected
                || current_rows.iter().any(row_is_selected);
            let involves_selected = current_is_selected
                || earlier_rows.iter().any(row_is_selected)
                || carried_is_selected;
            if !involves_selected {
                let reply_is_contradictory =
                    matches!(reply_status, CodexReplyLocator::Contradictory);
                let reply_overflowed_indented_locator =
                    matches!(reply_status, CodexReplyLocator::OverflowedIndentedLocator);
                let item_cwd_key =
                    codex_guarded_provider_cwd_key(item.get("cwd").and_then(Value::as_str));
                let item_declined = codex_item_is_confirmed_declined(item);
                let decision = classify_codex_reused_ordinary_terminal_locked(
                    &inner,
                    index,
                    session,
                    runtime,
                    generation,
                    key,
                    item,
                    item_command,
                    item_cwd_key.as_deref(),
                    item_declined,
                    reply_identity_with_run,
                    reply_is_contradictory,
                    reply_overflowed_indented_locator,
                    stream_status,
                    confirmed_current_turn_tag,
                    unconfirmed_turn_tag,
                    has_current_call,
                    already_retired_current,
                    &current_rows,
                    &earlier_rows,
                    launch_calls,
                );
                match decision {
                    OrdinaryCurrentDecision::Ownership(ownership) => ownership,
                    OrdinaryCurrentDecision::DropUnreportedDuplicate => {
                        engram_mark_checks_overlapped_by(
                            &mut inner,
                            index,
                            EngramWriterAct::UnreportedCommand,
                        );
                        CodexReusedTerminalOwnership::Ambiguous
                    }
                    OrdinaryCurrentDecision::Cleanup {
                        execution_id,
                        locator_key,
                    } => {
                        if Self::clear_collision_retained_codex_marker_locked(
                            &mut inner,
                            index,
                            runtime,
                            key,
                            &execution_id,
                        ) {
                            CodexReusedTerminalOwnership::ExactCollisionMarkerCleared {
                                locator_key,
                            }
                        } else {
                            CodexReusedTerminalOwnership::Ambiguous
                        }
                    }
                    OrdinaryCurrentDecision::Collision {
                        competing_execution_ids,
                        competing_carried_identities,
                        affects_current,
                        retain_collision_markers,
                    } => {
                        if let Some(command) = item_command {
                            pending_outputs = self
                                .settle_ambiguous_ordinary_codex_collision_locked(
                                    &mut inner,
                                    index,
                                    session,
                                    runtime,
                                    key,
                                    command,
                                    &competing_execution_ids,
                                    &competing_carried_identities,
                                    affects_current.then_some(generation),
                                    retain_collision_markers,
                                );
                        }
                        CodexReusedTerminalOwnership::AmbiguousOrdinarySettled { affects_current }
                    }
                }
            } else {
                let no_current_owner = !has_current_call && current_rows.is_empty();
                let reply_identity = if reply_exceeded_base_limit {
                    None
                } else {
                    raw_reply_identity
                };
                if let Some((reply_run_id, reply_path, reply_path_key)) = reply_identity {
                    let row_matches_reply = |row: &&TestRunCommandObservation| {
                        item_command.is_some_and(|cmd| {
                            EngramHost::reported_command_matches_observation(cmd, row)
                        }) && (row.artifact.as_ref().is_some_and(|artifact| {
                            artifact.run_id == reply_run_id
                                && test_run_path_key(&artifact.run_directory) == reply_path_key
                        }) || find_test_run_registration(&inner, reply_run_id).is_some_and(
                            |registration| {
                                registration.initiating_session_id == session
                                    && test_run_path_key(&registration.run_directory)
                                        == reply_path_key
                                    && registration.causal_binding.as_ref().is_some_and(|binding| {
                                        binding.execution_id() == row.execution_id
                                    })
                            },
                        ))
                    };
                    let matched_current_rows: Vec<&TestRunCommandObservation> = current_rows
                        .iter()
                        .copied()
                        .filter(|row| row_matches_reply(&row))
                        .collect();
                    let stream_matches_current =
                        stream_path_key.as_deref() == Some(reply_path_key.as_str());
                    let matches_current =
                        stream_matches_current || !matched_current_rows.is_empty();
                    let matched_earlier_rows: Vec<&TestRunCommandObservation> = earlier_rows
                        .iter()
                        .copied()
                        .filter(|row| row_matches_reply(&row))
                        .collect();
                    let matches_carried =
                        inner.sessions[index]
                            .engram
                            .carried_checks
                            .iter()
                            .any(|carried| {
                                carried.ends_by_report
                                    && carried.check.key == key
                                    && carried.check.end.is_none()
                                    && item_command.is_some_and(|cmd| {
                                        EngramHost::reported_command_matches_carried(cmd, carried)
                                    })
                                    && carried.run_directory.as_ref().is_some_and(|dir| {
                                        test_run_path_key(&dir.to_string_lossy()) == reply_path_key
                                    })
                            });
                    let matches_earlier = matches_carried || !matched_earlier_rows.is_empty();
                    return match (matches_current, matches_earlier) {
                        (true, false) => {
                            let matched_current_exec_id = match matched_current_rows.as_slice() {
                                [single] => Some(single.execution_id.as_str()),
                                _ => None,
                            };
                            let active_call_still_open =
                                has_current_call && !already_retired_current;
                            let provider_already_consumed = (already_retired_current
                                && launch_calls.retired_matches_current_settlement(
                                    key,
                                    Some(generation),
                                    matched_current_exec_id,
                                    Some(&reply_path_key),
                                ))
                                || (!matched_current_rows.is_empty()
                                    && matched_current_rows.iter().all(|row| {
                                        inner.sessions[index]
                                            .engram
                                            .has_consumed_codex_terminal(&row.execution_id)
                                            || (row.summary.ended_at.is_some()
                                                && !active_call_still_open)
                                    }));
                            if provider_already_consumed {
                                CodexReusedTerminalOwnership::AlreadyHandled
                            } else {
                                let pending_candidates: Vec<&TestRunCommandObservation> =
                                    if !matched_current_rows.is_empty() {
                                        matched_current_rows
                                            .into_iter()
                                            .filter(|row| {
                                                !inner.sessions[index]
                                                    .engram
                                                    .has_consumed_codex_terminal(&row.execution_id)
                                                    && (row.summary.ended_at.is_none()
                                                        || active_call_still_open)
                                            })
                                            .collect()
                                    } else {
                                        current_rows
                                            .iter()
                                            .copied()
                                            .filter(|row| {
                                                !inner.sessions[index]
                                                    .engram
                                                    .has_consumed_codex_terminal(&row.execution_id)
                                                    && (row.summary.ended_at.is_none()
                                                        || active_call_still_open)
                                            })
                                            .collect()
                                    };
                                match pending_candidates.as_slice() {
                                    [single] => CodexReusedTerminalOwnership::CurrentGeneration {
                                        execution_id: Some(single.execution_id.clone()),
                                        locator_key: Some(reply_path_key),
                                    },
                                    _ => CodexReusedTerminalOwnership::Ambiguous,
                                }
                            }
                        }
                        (false, true) => {
                            let (pending_earlier, done_earlier): (Vec<_>, Vec<_>) =
                                matched_earlier_rows.into_iter().partition(|row| {
                                    codex_earlier_row_needs_provider_end(
                                        &inner.sessions[index],
                                        row,
                                        key,
                                        &reply_path_key,
                                        None,
                                    )
                                });
                            if launch_calls.has_handled_earlier_terminal(key, &reply_path_key)
                                || (pending_earlier.is_empty() && !matches_carried)
                            {
                                CodexReusedTerminalOwnership::AlreadyHandled
                            } else if pending_earlier.len() > 1 || !done_earlier.is_empty() {
                                CodexReusedTerminalOwnership::Ambiguous
                            } else {
                                CodexReusedTerminalOwnership::EarlierGeneration {
                                    execution_id: pending_earlier
                                        .first()
                                        .map(|row| row.execution_id.clone()),
                                    carried_run_dir_key: matches_carried
                                        .then_some(reply_path_key.clone()),
                                    locator_key: reply_path_key,
                                    allow_unbound_observation: pending_earlier.is_empty()
                                        && matches_carried
                                        && done_earlier.is_empty(),
                                }
                            }
                        }
                        (false, false) if no_current_owner => {
                            if launch_calls.has_handled_earlier_terminal(key, &reply_path_key) {
                                return CodexReusedTerminalOwnership::AlreadyHandled;
                            }
                            match resolve_codex_earlier_unmatched_locator_locked(
                                &inner,
                                index,
                                session,
                                runtime,
                                Some(generation),
                                ConfirmedEarlierOrdinaryGen::from_option(
                                    launch_calls.replaying_closed_ordinary_generation(),
                                ),
                                key,
                                item,
                                CodexEventTurnFence::Untagged,
                                true,
                                reply_run_id,
                                reply_path,
                                reply_path_key,
                                &earlier_rows,
                            ) {
                                OrdinaryEarlierDecision::Resolution(
                                    CodexEarlierLocatorResolution::UnboundLocator {
                                        execution_id,
                                        locator_key,
                                    },
                                ) => CodexReusedTerminalOwnership::EarlierUnboundLocator {
                                    execution_id,
                                    locator_key,
                                },
                                _ => CodexReusedTerminalOwnership::Ambiguous,
                            }
                        }
                        (false, false)
                            if has_current_call
                                && stream_path_key.is_none()
                                && !launch_calls
                                    .has_handled_earlier_terminal(key, &reply_path_key) =>
                        {
                            let Some(command) = item_command else {
                                return CodexReusedTerminalOwnership::Ambiguous;
                            };
                            let registration_proves_other_owner =
                                find_test_run_registration(&inner, reply_run_id).is_some_and(
                                    |registration| {
                                        registration.initiating_session_id != session
                                            || test_run_path_key(&registration.run_directory)
                                                != reply_path_key
                                            || registration.causal_binding.is_some()
                                    },
                                );
                            let other_observation_owns_reply = artifact_run_owned_by_observation(
                                &inner,
                                reply_run_id,
                                &reply_path_key,
                            );
                            let open_carried_matches_command = inner.sessions[index]
                                .engram
                                .carried_checks
                                .iter()
                                .any(|carried| {
                                    carried.ends_by_report
                                        && carried.check.key == key
                                        && carried.check.end.is_none()
                                        && EngramHost::reported_command_matches_carried(
                                            command, carried,
                                        )
                                });
                            let earlier_row_matches_command = earlier_rows.iter().any(|row| {
                                EngramHost::reported_command_matches_observation(command, row)
                            });
                            if registration_proves_other_owner
                                || other_observation_owns_reply
                                || open_carried_matches_command
                                || earlier_row_matches_command
                            {
                                return CodexReusedTerminalOwnership::Ambiguous;
                            }
                            let matching_current: Vec<&TestRunCommandObservation> = current_rows
                                .iter()
                                .copied()
                                .filter(|row| {
                                    EngramHost::reported_command_matches_observation(command, row)
                                        && !codex_execution_bound_to_other_directory(
                                            &inner,
                                            session,
                                            &row.execution_id,
                                            &reply_path_key,
                                        )
                                })
                                .collect();
                            let current_exec_id = match matching_current.as_slice() {
                                [single] => Some(single.execution_id.as_str()),
                                _ => None,
                            };
                            if already_retired_current {
                                if launch_calls.retired_matches_current_settlement(
                                    key,
                                    Some(generation),
                                    current_exec_id,
                                    Some(&reply_path_key),
                                ) {
                                    return CodexReusedTerminalOwnership::AlreadyHandled;
                                }
                                return CodexReusedTerminalOwnership::Ambiguous;
                            }
                            if current_rows.is_empty() {
                                return CodexReusedTerminalOwnership::CurrentGeneration {
                                    execution_id: None,
                                    locator_key: Some(reply_path_key),
                                };
                            }
                            let pending_current: Vec<&TestRunCommandObservation> = matching_current
                                .into_iter()
                                .filter(|row| {
                                    !inner.sessions[index]
                                        .engram
                                        .has_consumed_codex_terminal(&row.execution_id)
                                })
                                .collect();
                            match pending_current.as_slice() {
                                [single] => CodexReusedTerminalOwnership::CurrentGeneration {
                                    execution_id: Some(single.execution_id.clone()),
                                    locator_key: Some(reply_path_key),
                                },
                                _ => CodexReusedTerminalOwnership::Ambiguous,
                            }
                        }
                        (true, true) | (false, false) => CodexReusedTerminalOwnership::Ambiguous,
                    };
                }

                // No RUN locator on wire while a selected launch collides with an
                // earlier execution:
                if no_current_owner {
                    return match resolve_codex_earlier_no_locator_locked(
                        &inner,
                        index,
                        session,
                        runtime,
                        Some(generation),
                        ConfirmedEarlierOrdinaryGen::from_option(
                            launch_calls.replaying_closed_ordinary_generation(),
                        ),
                        false,
                        key,
                        item,
                        CodexEventTurnFence::Untagged,
                        true,
                        &earlier_rows,
                    ) {
                        OrdinaryEarlierDecision::Resolution(
                            CodexEarlierLocatorResolution::MatchedUniqueNoLocator { execution_id },
                        ) => CodexReusedTerminalOwnership::EarlierUniqueNoLocator { execution_id },
                        _ => CodexReusedTerminalOwnership::Ambiguous,
                    };
                }

                if has_current_call
                    && let Some(command) = item.get("command").and_then(Value::as_str)
                {
                    let open_carried_matches_command = inner.sessions[index]
                        .engram
                        .carried_checks
                        .iter()
                        .any(|carried| {
                            carried.ends_by_report
                                && carried.check.key == key
                                && carried.check.end.is_none()
                                && EngramHost::reported_command_matches_carried(command, carried)
                        });
                    if !current_is_selected && open_carried_matches_command {
                        return match resolve_codex_earlier_no_locator_locked(
                            &inner,
                            index,
                            session,
                            runtime,
                            Some(generation),
                            ConfirmedEarlierOrdinaryGen::from_option(
                                launch_calls.replaying_closed_ordinary_generation(),
                            ),
                            false,
                            key,
                            item,
                            CodexEventTurnFence::Untagged,
                            true,
                            &earlier_rows,
                        ) {
                            OrdinaryEarlierDecision::Resolution(
                                CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
                                    execution_id,
                                },
                            ) => CodexReusedTerminalOwnership::EarlierUniqueNoLocator {
                                execution_id,
                            },
                            _ => CodexReusedTerminalOwnership::Ambiguous,
                        };
                    }
                    let earlier_matches_command = open_carried_matches_command
                        || (current_is_selected
                            && earlier_rows.iter().any(|row| {
                                EngramHost::reported_command_matches_observation(command, row)
                            }));
                    if !earlier_matches_command {
                        if already_retired_current {
                            return CodexReusedTerminalOwnership::AlreadyHandled;
                        }
                        let open_current: Vec<&TestRunCommandObservation> = current_rows
                            .iter()
                            .copied()
                            .filter(|row| {
                                !inner.sessions[index]
                                    .engram
                                    .has_consumed_codex_terminal(&row.execution_id)
                                    && (row.summary.ended_at.is_none() || has_current_call)
                            })
                            .collect();
                        return match open_current.as_slice() {
                            [] => CodexReusedTerminalOwnership::CurrentGeneration {
                                execution_id: None,
                                locator_key: None,
                            },
                            [single] => CodexReusedTerminalOwnership::CurrentGeneration {
                                execution_id: Some(single.execution_id.clone()),
                                locator_key: None,
                            },
                            _ => CodexReusedTerminalOwnership::Ambiguous,
                        };
                    }
                }

                // No RUN locator on wire and command identity also matches an earlier
                // execution (whether open or already settled): refuse to pick a winner
                // or fall through to Ambient/ordinary settlement.
                CodexReusedTerminalOwnership::Ambiguous
            }
        };
        if !pending_outputs.is_empty() {
            self.finish_launcher_outputs(session, pending_outputs);
        }
        ownership
    }
}

/// Classifies a turnless or successor-tagged terminal when Codex reuses an
/// item ID across turns in a pure-ordinary (`!involves_selected`) scenario.
/// Checks literal bound `RUN <dir>` locators and collision-retained cleanup first,
/// then distinct commands/provider cwds, then concurrent identical ordinary
/// collisions and unresolved collision-tail shielding.
#[allow(clippy::too_many_arguments)]
fn classify_codex_reused_ordinary_terminal_locked(
    inner: &StateInner,
    index: usize,
    session: &str,
    runtime: &RuntimeToken,
    generation: u64,
    key: &str,
    item: &Value,
    item_command: Option<&str>,
    item_cwd_key: Option<&str>,
    item_declined: bool,
    reply_identity: Option<(&str, &FsPath, String, bool)>,
    reply_is_contradictory: bool,
    reply_overflowed_indented_locator: bool,
    stream_status: Option<&CodexStreamLocatorStatus>,
    confirmed_current_turn_tag: bool,
    unconfirmed_turn_tag: bool,
    has_current_call: bool,
    already_retired_current: bool,
    current_rows: &[&TestRunCommandObservation],
    earlier_rows: &[&TestRunCommandObservation],
    launch_calls: &CodexLaunchCalls,
) -> OrdinaryCurrentDecision {
    let stream_is_contradictory =
        matches!(stream_status, Some(CodexStreamLocatorStatus::Contradictory));
    let stream_locator = match stream_status {
        Some(CodexStreamLocatorStatus::Observed(path)) => Some(path.as_path()),
        None
        | Some(
            CodexStreamLocatorStatus::CleanEmpty
            | CodexStreamLocatorStatus::UnprovenEmpty
            | CodexStreamLocatorStatus::Contradictory,
        ) => None,
    };
    let engram = &inner.sessions[index].engram;
    let current_provenance = EngramObservationProvenance::Runtime {
        token: runtime.clone(),
        turn_generation: generation,
    };
    let current_exec_id =
        test_run_command_execution_id(&inner.sessions[index], &current_provenance, key);
    let current_cwd_matches = codex_provider_cwd_matches_execution(
        inner,
        index,
        runtime,
        item_cwd_key,
        Some(&current_exec_id),
    );
    let open_carried: Vec<_> = engram
        .carried_checks
        .iter()
        .filter(|carried| {
            carried.ends_by_report && carried.check.key == key && carried.check.end.is_none()
        })
        .collect();

    if let Some((reply_run_id, reply_path, reply_path_key, reply_saw_run)) = reply_identity {
        let row_matches_reply = |row: &&TestRunCommandObservation| {
            item_command
                .is_some_and(|cmd| EngramHost::reported_command_matches_observation(cmd, row))
                && (row.artifact.as_ref().is_some_and(|artifact| {
                    artifact.run_id == reply_run_id
                        && codex_collision_run_dir_matches(
                            FsPath::new(&artifact.run_directory),
                            reply_path,
                        )
                }) || find_test_run_registration(inner, reply_run_id).is_some_and(
                    |registration| {
                        registration.initiating_session_id == session
                            && codex_collision_run_dir_matches(
                                FsPath::new(&registration.run_directory),
                                reply_path,
                            )
                            && registration
                                .causal_binding
                                .as_ref()
                                .is_some_and(|binding| binding.execution_id() == row.execution_id)
                    },
                ))
        };
        let matched_current_rows: Vec<&TestRunCommandObservation> = current_rows
            .iter()
            .copied()
            .filter(|row| row_matches_reply(&row))
            .collect();
        let stream_matches_current =
            stream_locator.is_some_and(|dir| codex_collision_run_dir_matches(dir, reply_path));
        let matches_current = stream_matches_current || !matched_current_rows.is_empty();
        let matched_earlier_rows: Vec<&TestRunCommandObservation> = earlier_rows
            .iter()
            .copied()
            .filter(|row| row_matches_reply(&row))
            .collect();
        let matches_carried = open_carried.iter().any(|carried| {
            item_command
                .is_some_and(|cmd| EngramHost::reported_command_matches_carried(cmd, carried))
                && carried
                    .run_directory
                    .as_deref()
                    .is_some_and(|dir| codex_collision_run_dir_matches(dir, reply_path))
        });
        let (pending_earlier, done_earlier): (Vec<_>, Vec<_>) =
            matched_earlier_rows.into_iter().partition(|row| {
                codex_earlier_row_needs_provider_end(
                    &inner.sessions[index],
                    row,
                    key,
                    &reply_path_key,
                    Some(reply_path),
                )
            });
        // Check late literal bound `RUN <dir>` proof for a collision-retained
        // execution BEFORE rejecting as already handled/consumed so ONLY its
        // marker clears (never on results:-only or STARTED-only lines).
        let active_call_still_open = has_current_call && !already_retired_current;
        let has_open_matched_current = (active_call_still_open && stream_matches_current)
            || matched_current_rows.iter().any(|row| {
                !engram.has_consumed_codex_terminal(&row.execution_id)
                    && (row.summary.ended_at.is_none() || active_call_still_open)
            });
        if reply_saw_run
            && !has_open_matched_current
            && pending_earlier.is_empty()
            && !matches_carried
            && let Some(exec_id) = codex_collision_retained_matches_reply(
                inner,
                index,
                session,
                runtime,
                None,
                None,
                key,
                item_command,
                reply_run_id,
                reply_path,
            )
        {
            return OrdinaryCurrentDecision::Cleanup {
                execution_id: exec_id,
                locator_key: reply_path_key,
            };
        }
        let matches_earlier =
            matches_carried || !pending_earlier.is_empty() || !done_earlier.is_empty();
        return match (matches_current, matches_earlier) {
            (true, false) => {
                let matched_current_exec_id = match matched_current_rows.as_slice() {
                    [single] => Some(single.execution_id.as_str()),
                    _ => None,
                };
                let provider_already_consumed = (already_retired_current
                    && launch_calls.retired_matches_current_settlement(
                        key,
                        Some(generation),
                        matched_current_exec_id,
                        Some(&reply_path_key),
                    ))
                    || (!matched_current_rows.is_empty()
                        && matched_current_rows.iter().all(|row| {
                            engram.has_consumed_codex_terminal(&row.execution_id)
                                || (row.summary.ended_at.is_some() && !active_call_still_open)
                        }));
                if provider_already_consumed {
                    OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::AlreadyHandled)
                } else {
                    let pending_candidates: Vec<&TestRunCommandObservation> =
                        if !matched_current_rows.is_empty() {
                            matched_current_rows
                                .into_iter()
                                .filter(|row| {
                                    !engram.has_consumed_codex_terminal(&row.execution_id)
                                        && (row.summary.ended_at.is_none()
                                            || active_call_still_open)
                                })
                                .collect()
                        } else {
                            current_rows
                                .iter()
                                .copied()
                                .filter(|row| {
                                    !engram.has_consumed_codex_terminal(&row.execution_id)
                                        && (row.summary.ended_at.is_none()
                                            || active_call_still_open)
                                })
                                .collect()
                        };
                    OrdinaryCurrentDecision::Ownership(match pending_candidates.as_slice() {
                        [single] => CodexReusedTerminalOwnership::CurrentGeneration {
                            execution_id: Some(single.execution_id.clone()),
                            locator_key: Some(reply_path_key),
                        },
                        [] if active_call_still_open => {
                            CodexReusedTerminalOwnership::CurrentGeneration {
                                execution_id: None,
                                locator_key: Some(reply_path_key),
                            }
                        }
                        _ => CodexReusedTerminalOwnership::Ambiguous,
                    })
                }
            }
            (false, true) => {
                if launch_calls.has_handled_earlier_terminal(key, &reply_path_key)
                    || (pending_earlier.is_empty() && !matches_carried)
                {
                    OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::AlreadyHandled)
                } else if pending_earlier.len() > 1 || !done_earlier.is_empty() {
                    OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous)
                } else {
                    OrdinaryCurrentDecision::Ownership(
                        CodexReusedTerminalOwnership::EarlierGeneration {
                            execution_id: pending_earlier
                                .first()
                                .map(|row| row.execution_id.clone()),
                            carried_run_dir_key: matches_carried.then_some(reply_path_key.clone()),
                            locator_key: reply_path_key,
                            allow_unbound_observation: pending_earlier.is_empty()
                                && matches_carried
                                && done_earlier.is_empty(),
                        },
                    )
                }
            }
            (true, true) => {
                OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous)
            }
            (false, false) => {
                if launch_calls.has_handled_earlier_terminal(key, &reply_path_key) {
                    return OrdinaryCurrentDecision::Ownership(
                        CodexReusedTerminalOwnership::AlreadyHandled,
                    );
                }
                let Some(command) = item_command else {
                    return OrdinaryCurrentDecision::Ownership(
                        CodexReusedTerminalOwnership::Ambiguous,
                    );
                };
                // Contradictory RUN locator owned by another session, directory,
                // causal binding, or observation never downgrades to weaker matching.
                let registration_proves_other_owner =
                    find_test_run_registration(inner, reply_run_id).is_some_and(|registration| {
                        registration.initiating_session_id != session
                            || !codex_collision_run_dir_matches(
                                FsPath::new(&registration.run_directory),
                                reply_path,
                            )
                            || registration.causal_binding.is_some()
                    });
                let other_observation_owns_reply =
                    artifact_run_owned_by_observation_native(inner, reply_run_id, reply_path);
                if registration_proves_other_owner || other_observation_owns_reply {
                    return OrdinaryCurrentDecision::Ownership(
                        CodexReusedTerminalOwnership::Ambiguous,
                    );
                }
                let open_unbound_current_rows: Vec<&TestRunCommandObservation> = current_rows
                    .iter()
                    .copied()
                    .filter(|row| {
                        AppState::codex_execution_awaits_provider_end_locked(
                            inner,
                            index,
                            runtime,
                            key,
                            &row.execution_id,
                        ) && EngramHost::reported_command_matches_observation(command, row)
                            && codex_provider_cwd_matches_execution(
                                inner,
                                index,
                                runtime,
                                item_cwd_key,
                                Some(&row.execution_id),
                            )
                            && !codex_execution_bound_to_other_native_directory(
                                inner,
                                session,
                                &row.execution_id,
                                reply_path,
                            )
                    })
                    .collect();
                let current_exec_unbound_open = !engram
                    .has_consumed_codex_terminal(&current_exec_id)
                    && !codex_execution_bound_to_other_native_directory(
                        inner,
                        session,
                        &current_exec_id,
                        reply_path,
                    );
                let has_open_active_check_for_key = current_cwd_matches
                    && current_exec_unbound_open
                    && engram.active_turn_checks.iter().any(|check| {
                        check.key == key
                            && check.end.is_none()
                            && engram_check_command_like(command, &check.command).as_ref()
                                == Some(&check.command)
                    });
                let current_unbound_candidate_open = current_cwd_matches
                    && (((has_current_call && !already_retired_current)
                        && ((current_rows.is_empty() && current_exec_unbound_open)
                            || !open_unbound_current_rows.is_empty()))
                        || !open_unbound_current_rows.is_empty()
                        || (has_open_active_check_for_key && current_rows.is_empty()));
                let current_unbound_open = current_unbound_candidate_open
                    && stream_locator.is_none()
                    && !stream_is_contradictory;
                let open_unbound_earlier_rows: Vec<&TestRunCommandObservation> = earlier_rows
                    .iter()
                    .copied()
                    .filter(|row| {
                        AppState::codex_execution_awaits_provider_end_locked(
                            inner,
                            index,
                            runtime,
                            key,
                            &row.execution_id,
                        ) && EngramHost::reported_command_matches_observation(command, row)
                            && codex_provider_cwd_matches_execution(
                                inner,
                                index,
                                runtime,
                                item_cwd_key,
                                Some(&row.execution_id),
                            )
                            && !codex_execution_bound_to_other_native_directory(
                                inner,
                                session,
                                &row.execution_id,
                                reply_path,
                            )
                    })
                    .collect();
                let open_unbound_carried: Vec<_> = open_carried
                    .iter()
                    .copied()
                    .filter(|carried| {
                        carried.run_directory.is_none()
                            && !carried
                                .execution_id
                                .as_deref()
                                .is_some_and(|exec_id| engram.has_consumed_codex_terminal(exec_id))
                            && EngramHost::reported_command_matches_carried(command, carried)
                            && codex_provider_cwd_matches_execution(
                                inner,
                                index,
                                runtime,
                                item_cwd_key,
                                carried.execution_id.as_deref(),
                            )
                            && carried.execution_id.as_deref().is_none_or(|exec_id| {
                                !codex_execution_bound_to_other_native_directory(
                                    inner, session, exec_id, reply_path,
                                )
                            })
                    })
                    .collect();
                let mut earlier_exec_ids = Vec::new();
                let mut seen_earlier = HashSet::new();
                for row in &open_unbound_earlier_rows {
                    if seen_earlier.insert(row.execution_id.as_str()) {
                        earlier_exec_ids.push(row.execution_id.clone());
                    }
                }
                let mut untagged_earlier = 0usize;
                let mut carried_identities = Vec::new();
                for carried in &open_unbound_carried {
                    carried_identities
                        .push((carried.check.host_turn_ref.clone(), carried.check.sequence));
                    if let Some(exec_id) = carried.execution_id.as_deref() {
                        if seen_earlier.insert(exec_id) {
                            earlier_exec_ids.push(exec_id.to_owned());
                        }
                    } else {
                        untagged_earlier += 1;
                    }
                }
                let earlier_count = earlier_exec_ids.len() + untagged_earlier;
                let has_matching_collision_retained = codex_has_matching_collision_retained(
                    inner,
                    index,
                    session,
                    runtime,
                    key,
                    command,
                    item_cwd_key,
                    Some(reply_path),
                );
                let has_competing_earlier = earlier_count > 0 || has_matching_collision_retained;
                if (current_unbound_open && has_competing_earlier)
                    || (current_unbound_candidate_open && stream_is_contradictory)
                {
                    let mut competing = earlier_exec_ids;
                    for row in &open_unbound_current_rows {
                        if !competing
                            .iter()
                            .any(|existing| existing == &row.execution_id)
                        {
                            competing.push(row.execution_id.clone());
                        }
                    }
                    if has_open_active_check_for_key
                        || !open_unbound_current_rows.is_empty()
                        || codex_command_is_recognized_test(Some(command))
                        || engram_declared_candidate(command).is_some()
                    {
                        if !competing
                            .iter()
                            .any(|existing| existing == &current_exec_id)
                        {
                            competing.push(current_exec_id);
                        }
                    }
                    return OrdinaryCurrentDecision::Collision {
                        competing_execution_ids: competing,
                        competing_carried_identities: carried_identities,
                        affects_current: true,
                        retain_collision_markers: has_competing_earlier,
                    };
                }
                if !current_unbound_open
                    && (earlier_count >= 2
                        || (earlier_count == 1 && has_matching_collision_retained))
                {
                    return OrdinaryCurrentDecision::Collision {
                        competing_execution_ids: earlier_exec_ids,
                        competing_carried_identities: carried_identities,
                        affects_current: false,
                        retain_collision_markers: true,
                    };
                }
                if current_unbound_open {
                    return OrdinaryCurrentDecision::Ownership(
                        match open_unbound_current_rows.as_slice() {
                            [] => CodexReusedTerminalOwnership::CurrentGeneration {
                                execution_id: None,
                                locator_key: Some(reply_path_key),
                            },
                            [single] => CodexReusedTerminalOwnership::CurrentGeneration {
                                execution_id: Some(single.execution_id.clone()),
                                locator_key: Some(reply_path_key),
                            },
                            _ => CodexReusedTerminalOwnership::Ambiguous,
                        },
                    );
                }
                if earlier_count == 1 {
                    return OrdinaryCurrentDecision::Ownership(
                        CodexReusedTerminalOwnership::EarlierUnboundLocator {
                            execution_id: earlier_exec_ids.into_iter().next(),
                            locator_key: reply_path_key,
                        },
                    );
                }
                OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous)
            }
        };
    }

    // No valid RUN locator on wire (or contradictory launcher output).
    let Some(command) = item_command else {
        return OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous);
    };
    let open_current_rows: Vec<&TestRunCommandObservation> = current_rows
        .iter()
        .copied()
        .filter(|row| {
            AppState::codex_execution_awaits_provider_end_locked(
                inner,
                index,
                runtime,
                key,
                &row.execution_id,
            ) && EngramHost::reported_command_matches_observation(command, row)
                && codex_provider_cwd_matches_execution(
                    inner,
                    index,
                    runtime,
                    item_cwd_key,
                    Some(&row.execution_id),
                )
        })
        .collect();
    let has_open_active_check = current_cwd_matches
        && engram.active_turn_checks.iter().any(|check| {
            check.key == key
                && check.end.is_none()
                && engram_check_command_like(command, &check.command).as_ref()
                    == Some(&check.command)
        });
    let current_open = current_cwd_matches
        && ((has_current_call && !already_retired_current)
            || !open_current_rows.is_empty()
            || has_open_active_check);

    let open_earlier_rows: Vec<&TestRunCommandObservation> = earlier_rows
        .iter()
        .copied()
        .filter(|row| {
            AppState::codex_execution_awaits_provider_end_locked(
                inner,
                index,
                runtime,
                key,
                &row.execution_id,
            ) && EngramHost::reported_command_matches_observation(command, row)
                && codex_provider_cwd_matches_execution(
                    inner,
                    index,
                    runtime,
                    item_cwd_key,
                    Some(&row.execution_id),
                )
        })
        .collect();
    let open_matching_carried: Vec<_> = open_carried
        .iter()
        .copied()
        .filter(|carried| {
            !carried
                .execution_id
                .as_deref()
                .is_some_and(|exec_id| engram.has_consumed_codex_terminal(exec_id))
                && EngramHost::reported_command_matches_carried(command, carried)
                && codex_provider_cwd_matches_execution(
                    inner,
                    index,
                    runtime,
                    item_cwd_key,
                    carried.execution_id.as_deref(),
                )
        })
        .collect();
    let mut open_earlier_exec_ids: Vec<String> = Vec::new();
    let mut seen_earlier: HashSet<&str> = HashSet::new();
    for row in &open_earlier_rows {
        if seen_earlier.insert(row.execution_id.as_str()) {
            open_earlier_exec_ids.push(row.execution_id.clone());
        }
    }
    let mut untagged_open_carried = 0usize;
    let mut competing_carried_identities = Vec::new();
    for carried in &open_matching_carried {
        competing_carried_identities
            .push((carried.check.host_turn_ref.clone(), carried.check.sequence));
        if let Some(exec_id) = carried.execution_id.as_deref() {
            if seen_earlier.insert(exec_id) {
                open_earlier_exec_ids.push(exec_id.to_owned());
            }
        } else {
            untagged_open_carried += 1;
        }
    }
    let open_earlier_count = open_earlier_exec_ids.len() + untagged_open_carried;
    let has_matching_collision_retained = codex_has_matching_collision_retained(
        inner,
        index,
        session,
        runtime,
        key,
        command,
        item_cwd_key,
        None,
    );

    // A confirmed current-turn `status: "declined"` (with no exit code and no
    // streamed/contradictory launcher evidence) proves the current execution
    // never ran (and can never emit a `RUN` terminal to release a collision
    // marker). Route directly to `CurrentGeneration` when the open current row
    // is unambiguous and uncontradicted so `record_codex_command_completed`
    // abandons ONLY the denied execution while preserving any open earlier
    // execution and its overlap protection intact.
    let all_open_current_rows_count = current_rows
        .iter()
        .filter(|row| {
            AppState::codex_execution_awaits_provider_end_locked(
                inner,
                index,
                runtime,
                key,
                &row.execution_id,
            )
        })
        .count();
    let has_mismatched_open_active_check = engram.active_turn_checks.iter().any(|check| {
        check.key == key
            && check.end.is_none()
            && engram_check_command_like(command, &check.command).as_ref() != Some(&check.command)
    });
    let active_check_output_cut = engram
        .active_turn_checks
        .iter()
        .any(|check| check.key == key && check.end.is_none() && check.runtime_output_cut);
    let stream_proves_no_launcher_evidence = !active_check_output_cut
        && if codex_command_is_test_launcher(Some(command)) {
            matches!(stream_status, Some(CodexStreamLocatorStatus::CleanEmpty))
        } else {
            matches!(
                stream_status,
                None | Some(CodexStreamLocatorStatus::CleanEmpty)
            )
        };
    if confirmed_current_turn_tag
        && item_declined
        && current_open
        && !reply_is_contradictory
        && !reply_overflowed_indented_locator
        && stream_proves_no_launcher_evidence
        && !engram.has_consumed_codex_terminal(&current_exec_id)
        && all_open_current_rows_count == open_current_rows.len()
        && open_current_rows.len() <= 1
        && !has_mismatched_open_active_check
    {
        return OrdinaryCurrentDecision::Ownership(
            CodexReusedTerminalOwnership::CurrentGeneration {
                execution_id: open_current_rows
                    .first()
                    .map(|row| row.execution_id.clone()),
                locator_key: None,
            },
        );
    }

    // 1. Contradictory launcher output while the current execution is open, OR
    //    concurrent open current + open earlier (or unresolved collision tail)
    //    with the same command and no RUN locator -> settle Unknown and finish
    //    the current card as Error. Install collision-retained overlap markers
    //    ONLY when an open earlier or retained competitor exists; a sole open
    //    current execution whose own terminal carried contradictory output has
    //    already ended and forgets its ordinary running marker instead.
    let has_competing_earlier = open_earlier_count > 0 || has_matching_collision_retained;
    if current_open && (reply_is_contradictory || has_competing_earlier) {
        let mut competing_execution_ids = open_earlier_exec_ids;
        for row in &open_current_rows {
            if !competing_execution_ids
                .iter()
                .any(|existing| existing == &row.execution_id)
            {
                competing_execution_ids.push(row.execution_id.clone());
            }
        }
        if has_open_active_check
            || !open_current_rows.is_empty()
            || codex_command_is_recognized_test(Some(command))
            || engram_declared_candidate(command).is_some()
        {
            if !competing_execution_ids
                .iter()
                .any(|existing| existing == &current_exec_id)
            {
                competing_execution_ids.push(current_exec_id);
            }
        }
        return OrdinaryCurrentDecision::Collision {
            competing_execution_ids,
            competing_carried_identities,
            affects_current: true,
            retain_collision_markers: has_competing_earlier,
        };
    }
    if reply_is_contradictory {
        return OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous);
    }

    let matching_ended_current_rows: Vec<&TestRunCommandObservation> =
        if !current_open && current_cwd_matches {
            current_rows
                .iter()
                .copied()
                .filter(|row| {
                    EngramHost::reported_command_matches_observation(command, row)
                        && codex_provider_cwd_matches_execution(
                            inner,
                            index,
                            runtime,
                            item_cwd_key,
                            Some(&row.execution_id),
                        )
                        && (row.summary.ended_at.is_some()
                            || engram.has_consumed_codex_terminal(&row.execution_id))
                })
                .collect()
        } else {
            Vec::new()
        };

    // Keep a recognized confirmed current-turn locatorless duplicate/mirror of
    // an already-retired current execution (declined or settled) idempotent
    // ahead of every earlier-count fallback (Step 2 `Collision` and Step 4
    // `EarlierUniqueNoLocator`), keep proven contradictory current-turn frames
    // on the conservative collision path, and drop unproven evicted-FIFO ended
    // rows as `Ambiguous` without side effects rather than fabricating
    // `Contradictory` or settling an open earlier execution.
    if confirmed_current_turn_tag
        && !current_open
        && !matches!(
            stream_status,
            Some(CodexStreamLocatorStatus::Observed(_) | CodexStreamLocatorStatus::Contradictory)
        )
        && current_cwd_matches
        && all_open_current_rows_count == 0
        && !has_mismatched_open_active_check
    {
        let mut unproven_evicted_current_ended = false;
        let retired_match = match (current_rows.len(), matching_ended_current_rows.as_slice()) {
            (0, []) => launch_calls.retired_matches_current_settled(
                key,
                Some(generation),
                command,
                item,
                item_declined,
                None,
            ),
            (1, [single]) if single.execution_id == current_exec_id => {
                match launch_calls.retired_matches_current_settled(
                    key,
                    Some(generation),
                    command,
                    item,
                    item_declined,
                    Some(&single.execution_id),
                ) {
                    CodexRetiredCurrentMatch::None => {
                        if engram.has_consumed_codex_terminal(&single.execution_id)
                            && single.summary.ended_at.is_some()
                        {
                            closed_current_observation_matches_mirror(
                                single,
                                item,
                                item_declined,
                                engram.has_declined_codex_terminal(&single.execution_id),
                            )
                        } else {
                            // Ended current row whose FIFO consumption record was
                            // evicted (or lacks recorded disposition): lack of proof
                            // fences routing as `Ambiguous` (no side effects) rather
                            // than fabricating `Contradictory` -> `Collision` or
                            // falling through to `EarlierUniqueNoLocator`.
                            unproven_evicted_current_ended = true;
                            CodexRetiredCurrentMatch::None
                        }
                    }
                    other => other,
                }
            }
            _ => {
                if !matching_ended_current_rows.is_empty() {
                    unproven_evicted_current_ended = true;
                }
                CodexRetiredCurrentMatch::None
            }
        };
        match retired_match {
            CodexRetiredCurrentMatch::ExactMirror => {
                return OrdinaryCurrentDecision::Ownership(
                    CodexReusedTerminalOwnership::AlreadyHandled,
                );
            }
            CodexRetiredCurrentMatch::Contradictory => {
                if open_earlier_count > 0 {
                    return OrdinaryCurrentDecision::Collision {
                        competing_execution_ids: open_earlier_exec_ids,
                        competing_carried_identities,
                        affects_current: false,
                        retain_collision_markers: true,
                    };
                }
                return OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous);
            }
            CodexRetiredCurrentMatch::None => {
                if unproven_evicted_current_ended {
                    return OrdinaryCurrentDecision::Ownership(
                        CodexReusedTerminalOwnership::Ambiguous,
                    );
                }
            }
        }
    }

    let current_turn_ref = engram.observed_turn_ref();
    let has_current_turn_active_check = engram.active_turn_checks.iter().any(|check| {
        check.key == key
            && (check.end.is_none()
                || current_turn_ref.is_some_and(|turn_ref| check.host_turn_ref == turn_ref))
    });

    // 1b. An unconfirmed (turnless or provisional-tagged), locatorless terminal
    //     cannot settle or collide open earlier executions when `!current_open`
    //     and either the current generation already has a matching closed/
    //     consumed/retired execution OR an earlier generation in the same
    //     bounded `(session, runtime, key, command, cwd)` scope already closed
    //     cleanly (mirroring the idle route's clean-closed protection): without
    //     a confirmed turn tag or locator it is indistinguishable from a
    //     duplicate mirror of that closed execution. Drop it as `Ambiguous`
    //     ahead of Step 2 (`Collision`) and Step 4 (`EarlierUniqueNoLocator`)
    //     so open earlier executions and their overlap markers remain intact
    //     until independent proof or bounded lifecycle settlement.
    let has_clean_done_earlier = earlier_rows.iter().any(|row| {
        codex_row_is_clean_closed_matching(inner, index, runtime, key, command, item_cwd_key, row)
    });
    if !current_open
        && unconfirmed_turn_tag
        && (has_clean_done_earlier
            || (current_cwd_matches
                && (!matching_ended_current_rows.is_empty()
                    || launch_calls.retired_matches_current_settled(
                        key,
                        Some(generation),
                        command,
                        item,
                        item_declined,
                        None,
                    ) != CodexRetiredCurrentMatch::None
                    || launch_calls.retired_matches_current_settled(
                        key,
                        Some(generation),
                        command,
                        item,
                        item_declined,
                        Some(&current_exec_id),
                    ) != CodexRetiredCurrentMatch::None)))
    {
        let row_cleanly_settled = |row: &TestRunCommandObservation| {
            !AppState::codex_execution_awaits_provider_end_locked(
                inner,
                index,
                runtime,
                key,
                &row.execution_id,
            ) && !engram.is_collision_retained_codex_execution(&row.execution_id)
                && row.summary.ended_at.is_some()
                && matches!(
                    row.summary.state,
                    TestRunState::Passed | TestRunState::Failed
                )
                && row.summary.error.is_none()
        };
        let has_clean_settled_matching_earlier = earlier_rows.iter().any(|row| {
            row_cleanly_settled(row)
                && EngramHost::reported_command_matches_observation(command, row)
                && codex_provider_cwd_matches_execution(
                    inner,
                    index,
                    runtime,
                    item_cwd_key,
                    Some(&row.execution_id),
                )
        });
        let only_clean_settled_history_without_owner = has_clean_settled_matching_earlier
            && !item_declined
            && !stream_is_contradictory
            && stream_locator.is_none()
            && !reply_overflowed_indented_locator
            && inner.sessions[index].runtime.runtime_token().as_ref() == Some(runtime)
            && inner.sessions[index].active_turn_generation == generation
            && !has_current_call
            && !already_retired_current
            && current_rows.is_empty()
            && !has_current_turn_active_check
            && !engram.has_consumed_codex_terminal(&current_exec_id)
            && !engram.running_command_keys.contains_key(key)
            && !engram.evicted_running_command_keys.contains(key)
            && !engram
                .running_command_worktrees
                .iter()
                .any(|(running, _)| running == key)
            && open_earlier_count == 0
            && !engram
                .carried_checks
                .iter()
                .any(|carried| carried.check.key == key && carried.check.end.is_none())
            && !has_matching_collision_retained
            && !engram
                .running_codex_tests
                .iter()
                .any(|running| running.key == key && running.runtime == *runtime)
            && !earlier_rows.is_empty()
            && earlier_rows.iter().all(|row| row_cleanly_settled(row))
            && !inner.engram_reported_command_starts.has_unsettled_entry(
                session,
                inner.sessions[index].session.agent,
                Some(runtime),
                key,
            );
        if only_clean_settled_history_without_owner {
            return OrdinaryCurrentDecision::DropUnreportedDuplicate;
        }
        return OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous);
    }

    let confirmed_current_without_current_owner = confirmed_current_turn_tag
        && !has_current_call
        && !already_retired_current
        && current_rows.is_empty()
        && !has_current_turn_active_check;

    // 2. No open current matching command, but >= 2 open earlier (or 1 open
    //    earlier + unresolved collision tail) -> settle earlier Unknown with
    //    collision-retained markers, unless a confirmed current-tagged frame
    //    has zero current ownership evidence on `key` (potential completion-only
    //    invocation of the active turn: preserve earlier runs as `Ambiguous`).
    if !current_open
        && (open_earlier_count >= 2 || (open_earlier_count == 1 && has_matching_collision_retained))
    {
        if confirmed_current_without_current_owner {
            return OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous);
        }
        return OrdinaryCurrentDecision::Collision {
            competing_execution_ids: open_earlier_exec_ids,
            competing_carried_identities,
            affects_current: false,
            retain_collision_markers: true,
        };
    }

    // 3. Unique open current command (including distinct command, non-test
    //    command, or settled-earlier boundary when earlier A is cleanly settled).
    if current_open {
        return OrdinaryCurrentDecision::Ownership(match open_current_rows.as_slice() {
            [] => CodexReusedTerminalOwnership::CurrentGeneration {
                execution_id: None,
                locator_key: None,
            },
            [single] => CodexReusedTerminalOwnership::CurrentGeneration {
                execution_id: Some(single.execution_id.clone()),
                locator_key: None,
            },
            _ => CodexReusedTerminalOwnership::Ambiguous,
        });
    }

    // 4. Unique open earlier command (e.g. reverse-order settlement after a
    //    distinct current command already retired). A confirmed active-turn
    //    tagged frame with zero current ownership evidence on `key` could be a
    //    completion-only invocation on the current turn and must NOT settle an
    //    earlier carried execution without a RUN locator.
    if open_earlier_count == 1 {
        if confirmed_current_without_current_owner {
            return OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous);
        }
        return OrdinaryCurrentDecision::Ownership(
            CodexReusedTerminalOwnership::EarlierUniqueNoLocator {
                execution_id: open_earlier_exec_ids.into_iter().next(),
            },
        );
    }

    if already_retired_current
        || has_matching_collision_retained
        || earlier_rows.iter().any(|row| {
            EngramHost::reported_command_matches_observation(command, row)
                && codex_provider_cwd_matches_execution(
                    inner,
                    index,
                    runtime,
                    item_cwd_key,
                    Some(&row.execution_id),
                )
                && (row.summary.ended_at.is_some()
                    || engram.has_consumed_codex_terminal(&row.execution_id))
        })
        || current_rows.iter().any(|row| {
            EngramHost::reported_command_matches_observation(command, row)
                && codex_provider_cwd_matches_execution(
                    inner,
                    index,
                    runtime,
                    item_cwd_key,
                    Some(&row.execution_id),
                )
                && (row.summary.ended_at.is_some()
                    || engram.has_consumed_codex_terminal(&row.execution_id))
        })
    {
        return OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::AlreadyHandled);
    }
    // 5. Completion-only distinct command explicitly tagged with the confirmed
    //    active turn when no matching earlier execution, collision tail, done
    //    row, or current call/row/check exists on `key`: allow recording its
    //    visible command card on the active turn without touching earlier runs
    //    or awarding test credit. Untagged or provisional-turn frames remain
    //    `Ambiguous`.
    if confirmed_current_turn_tag
        && !has_current_call
        && !already_retired_current
        && current_rows.is_empty()
        && !has_current_turn_active_check
    {
        return OrdinaryCurrentDecision::Ownership(
            CodexReusedTerminalOwnership::CurrentGeneration {
                execution_id: None,
                locator_key: None,
            },
        );
    }
    OrdinaryCurrentDecision::Ownership(CodexReusedTerminalOwnership::Ambiguous)
}

/// Fallback mirror classifier for a confirmed current-turn locatorless
/// terminal when `launch_calls.retired_matches_current_settled` returns `None`
/// (including retired-table saturation, missing entry, or
/// generation/command/cwd/selected/execution-ID mismatch) and an exact ended,
/// consumed current-generation observation (`single`) exists.
///
/// Returns `ExactMirror` (`AlreadyHandled`) only on positive non-contradictory
/// proof matching either (a) an accepted clean-`declined` disposition recorded
/// in the bounded `consumed_codex_terminal_executions` FIFO alongside
/// `Unknown`/`None` summary state, or (b) a non-declined settled exit matching
/// `(single.summary.state, single.summary.exit_code)`. Evicted-FIFO or
/// otherwise unproven ended rows are routed directly to `Ambiguous` (`Drop`,
/// zero side effects) by the caller without invoking this fallback. Within this
/// fallback (invoked only when `consumed && ended_at.is_some()`),
/// `launch_only`/`declared_verdict_pending`/`interrupted` rows or exit/decline
/// mismatches return `Contradictory` (`Collision` retaining overlap markers
/// when earlier executions remain open; `Ambiguous` -> `Drop` when none remain
/// open).
fn closed_current_observation_matches_mirror(
    single: &TestRunCommandObservation,
    item: &Value,
    item_declined: bool,
    accepted_clean_declined: bool,
) -> CodexRetiredCurrentMatch {
    if single.launch_only || single.declared_verdict_pending || single.summary.interrupted {
        return CodexRetiredCurrentMatch::Contradictory;
    }
    if item_declined {
        return if accepted_clean_declined
            && single.summary.state == TestRunState::Unknown
            && single.summary.exit_code.is_none()
        {
            CodexRetiredCurrentMatch::ExactMirror
        } else {
            CodexRetiredCurrentMatch::Contradictory
        };
    }
    if accepted_clean_declined {
        return CodexRetiredCurrentMatch::Contradictory;
    }
    let exact_exit_match = match EngramHost::codex_command_exit(item) {
        EngramCommandExit::Code(0) => {
            single.summary.state == TestRunState::Passed && single.summary.exit_code == Some(0)
        }
        EngramCommandExit::Code(code) => {
            single.summary.state == TestRunState::Failed && single.summary.exit_code == Some(code)
        }
        EngramCommandExit::ReportedSuccess => {
            single.summary.state == TestRunState::Passed && single.summary.exit_code.is_none()
        }
        EngramCommandExit::Unknown | EngramCommandExit::NotFinished => false,
    };
    if exact_exit_match {
        CodexRetiredCurrentMatch::ExactMirror
    } else {
        CodexRetiredCurrentMatch::Contradictory
    }
}
