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
    CodexLaunchCalls, CodexLauncherTurn, codex_reply_exact_run_locator, codex_reply_run_locator,
};
use crate::engram::check::{EngramCommandExit, engram_observed_focused_launch};
use crate::engram::host_adapter::sha256_hex;
use crate::engram::turn_checks::{EngramHost, EngramVerificationKind};
use crate::runtime::{CodexTurnState, SharedCodexSessionState};
use crate::session::RuntimeToken;
use crate::state::{AppState, SessionRecord, StateInner};
use crate::test_run::{
    TestRunCausalBinding, TestRunCommandObservation, TestRunRegistration,
    is_selected_check_command, is_selected_codex_launcher_command, test_run_command_execution_id,
    test_run_path_key, test_run_runtime_identity,
};
use serde_json::Value;
#[cfg(test)]
use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path as FsPath;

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
    let matches_reply = |row: &TestRunCommandObservation| {
        row.artifact.as_ref().is_some_and(|artifact| {
            artifact.run_id == reply_run_id
                && test_run_path_key(&artifact.run_directory) == reply_path_key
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
        let (settled_exec, settled_loc) = reused_ownership.current_settlement();
        // Retire the active call before acquiring `StateInner` so a concurrent
        // registration Phase 2 cannot observe a stale live token after a real
        // provider terminal has been accepted.
        launch_calls.retire_active_terminal_item_with_settlement(
            key,
            runtime_generation,
            item,
            settled_exec.clone(),
            settled_loc,
            provisional_turn,
        );
        if is_terminal_exit {
            state.mark_codex_provider_terminal_consumed_if_observed(
                session_id,
                runtime_token,
                runtime_generation,
                key,
                settled_exec.as_deref(),
            );
        }
    }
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
}

fn codex_earlier_row_needs_provider_end(
    record: &SessionRecord,
    row: &TestRunCommandObservation,
    key: &str,
    reply_path_key: &str,
) -> bool {
    if record.engram.has_consumed_codex_terminal(&row.execution_id) {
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
                            test_run_path_key(&dir.to_string_lossy()) == reply_path_key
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

/// Resolves an outputless (or unmatched-locator) earlier terminal on a key
/// when selected ownership may collide across open and already-settled
/// executions. Pure ordinary-only keys return `NoLocator`; selected keys
/// require a uniquely proven open/pending execution across BOTH open and
/// already-settled rows, dropping collisions as `DropNoOp`.
fn resolve_codex_earlier_no_locator_locked(
    inner: &StateInner,
    index: usize,
    session: &str,
    key: &str,
    item: &Value,
    earlier_rows: &[&TestRunCommandObservation],
) -> CodexEarlierLocatorResolution {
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
    let involves_selected = item_is_selected
        || earlier_rows
            .iter()
            .any(|row| codex_row_is_selected(inner, session, row))
        || open_carried
            .iter()
            .any(|carried| is_selected_check_command(&carried.check.command));
    if !involves_selected {
        // Pure ordinary-only key: preserve base ByCommand handling unchanged.
        return CodexEarlierLocatorResolution::NoLocator;
    }
    let Some(command) = item.get("command").and_then(Value::as_str) else {
        return CodexEarlierLocatorResolution::DropNoOp;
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
        return CodexEarlierLocatorResolution::DropNoOp;
    }
    if let Some(row) = matching_rows.first() {
        if !codex_earlier_row_needs_provider_end(&inner.sessions[index], row, key, "") {
            return CodexEarlierLocatorResolution::DropNoOp;
        }
        return CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
            execution_id: Some(row.execution_id.clone()),
        };
    }
    let carried = matching_carried[0];
    if carried.execution_id.as_deref().is_some_and(|exec_id| {
        inner.sessions[index]
            .engram
            .has_consumed_codex_terminal(exec_id)
    }) {
        return CodexEarlierLocatorResolution::DropNoOp;
    }
    CodexEarlierLocatorResolution::MatchedUniqueNoLocator {
        execution_id: carried.execution_id.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_codex_earlier_unmatched_locator_locked(
    inner: &StateInner,
    index: usize,
    session: &str,
    key: &str,
    item: &Value,
    reply_run_id: &str,
    reply_path_key: String,
    earlier_rows: &[&TestRunCommandObservation],
) -> CodexEarlierLocatorResolution {
    // Only a registration for another session, another directory, or an
    // explicit causal binding proves a different execution owns this run ID.
    // An ordinary registration of this session with `causal_binding: None`
    // still belongs to the unambiguous ordinary carried check below.
    let registration_proves_other_owner = find_test_run_registration(inner, reply_run_id)
        .is_some_and(|registration| {
            registration.initiating_session_id != session
                || test_run_path_key(&registration.run_directory) != reply_path_key
                || registration.causal_binding.is_some()
        });
    let other_observation_owns_reply =
        artifact_run_owned_by_observation(inner, reply_run_id, &reply_path_key);
    if registration_proves_other_owner || other_observation_owns_reply {
        return CodexEarlierLocatorResolution::DropNoOp;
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
        key,
        item,
        earlier_rows,
    ) {
        CodexEarlierLocatorResolution::DropNoOp => {
            return CodexEarlierLocatorResolution::DropNoOp;
        }
        CodexEarlierLocatorResolution::NoLocator => None,
        CodexEarlierLocatorResolution::MatchedUniqueNoLocator { execution_id } => execution_id,
        other => return other,
    };
    if let Some(exec_id) = resolved_exec_id.as_deref()
        && codex_execution_bound_to_other_directory(inner, session, exec_id, &reply_path_key)
    {
        return CodexEarlierLocatorResolution::DropNoOp;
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
        CodexEarlierLocatorResolution::UnboundLocator {
            execution_id: resolved_exec_id,
            locator_key: reply_path_key,
        }
    } else {
        CodexEarlierLocatorResolution::DropNoOp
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
                .mark_codex_terminal_consumed(&execution_id);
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

    /// Resolves an optional locator-proven earlier observation / carried run
    /// directory when a terminal is excluded from the current generation
    /// (explicit earlier turn tag or active-call mismatch) or arrives while
    /// the session is idle (`exclude_generation: None`). Keeps a known settled
    /// or nonmatching locator distinct from a frame with no locator so
    /// duplicates never downgrade to a wildcard filter.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_codex_earlier_locator_target(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        exclude_generation: Option<u64>,
        key: &str,
        item: &Value,
        launch_calls: &CodexLaunchCalls,
    ) -> CodexEarlierLocatorResolution {
        let item_command = item.get("command").and_then(Value::as_str);
        let reply_locator = codex_command_is_test_launcher(item_command)
            .then(|| codex_reply_run_locator(item))
            .flatten();
        let reply_identity = reply_locator.as_deref().and_then(|path| {
            let run_id = path.file_name()?.to_str()?;
            Some((run_id, test_run_path_key(&path.to_string_lossy())))
        });
        if let Some((_, ref reply_path_key)) = reply_identity
            && launch_calls.has_handled_earlier_terminal(key, reply_path_key)
        {
            return CodexEarlierLocatorResolution::AlreadyHandledEarlier;
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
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
        let Some((reply_run_id, reply_path_key)) = reply_identity else {
            return resolve_codex_earlier_no_locator_locked(
                &inner,
                index,
                session,
                key,
                item,
                &earlier_rows,
            );
        };
        let row_matches_reply = |row: &&TestRunCommandObservation| {
            item_command
                .is_some_and(|cmd| EngramHost::reported_command_matches_observation(cmd, row))
                && (row.artifact.as_ref().is_some_and(|artifact| {
                    artifact.run_id == reply_run_id
                        && test_run_path_key(&artifact.run_directory) == reply_path_key
                }) || find_test_run_registration(&inner, reply_run_id).is_some_and(
                    |registration| {
                        registration.initiating_session_id == session
                            && test_run_path_key(&registration.run_directory) == reply_path_key
                            && registration
                                .causal_binding
                                .as_ref()
                                .is_some_and(|binding| binding.execution_id() == row.execution_id)
                    },
                ))
        };
        if current_rows.iter().any(row_matches_reply) {
            return CodexEarlierLocatorResolution::DropNoOp;
        }
        let matched_earlier: Vec<&TestRunCommandObservation> = earlier_rows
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
                )
            });
        let matched_carried = inner.sessions[index]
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
        resolve_codex_earlier_unmatched_locator_locked(
            &inner,
            index,
            session,
            key,
            item,
            reply_run_id,
            reply_path_key,
            &earlier_rows,
        )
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
        match self.resolve_codex_earlier_locator_target(
            session_id,
            runtime_token,
            Some(generation),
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
            | CodexEarlierLocatorResolution::DropNoOp => false,
        }
    }

    /// Resolves ownership of a turnless or successor-tagged terminal when
    /// Codex reuses an item ID across turns in a collision involving a
    /// selected launch (including after `active` retirement and against
    /// already-settled earlier executions). Pure ordinary-to-ordinary commands
    /// without selected launches return `Unambiguous`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn classify_codex_reused_terminal(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: u64,
        key: &str,
        item: &Value,
        stream_locator: Option<&FsPath>,
        has_current_call: bool,
        current_call_is_selected: bool,
        already_retired_current: bool,
        launch_calls: &CodexLaunchCalls,
    ) -> CodexReusedTerminalOwnership {
        let item_command = item.get("command").and_then(Value::as_str);
        let reply_locator = codex_command_is_test_launcher(item_command)
            .then(|| codex_reply_run_locator(item))
            .flatten();
        let reply_identity = reply_locator.as_deref().and_then(|path| {
            let run_id = path.file_name()?.to_str()?;
            Some((run_id, test_run_path_key(&path.to_string_lossy())))
        });
        let stream_path_key = stream_locator.map(|path| test_run_path_key(&path.to_string_lossy()));

        let inner = self.inner.lock().expect("state mutex poisoned");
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
        let has_open_carried = inner.sessions[index]
            .engram
            .carried_checks
            .iter()
            .any(|carried| {
                carried.ends_by_report && carried.check.key == key && carried.check.end.is_none()
            });
        let has_any_earlier = has_open_carried || !earlier_rows.is_empty();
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
        let involves_selected =
            current_is_selected || earlier_rows.iter().any(row_is_selected) || carried_is_selected;
        if !involves_selected {
            return CodexReusedTerminalOwnership::Unambiguous;
        }
        let no_current_owner = !has_current_call && current_rows.is_empty();

        if let Some((reply_run_id, reply_path_key)) = reply_identity {
            let row_matches_reply = |row: &&TestRunCommandObservation| {
                item_command
                    .is_some_and(|cmd| EngramHost::reported_command_matches_observation(cmd, row))
                    && (row.artifact.as_ref().is_some_and(|artifact| {
                        artifact.run_id == reply_run_id
                            && test_run_path_key(&artifact.run_directory) == reply_path_key
                    }) || find_test_run_registration(&inner, reply_run_id).is_some_and(
                        |registration| {
                            registration.initiating_session_id == session
                                && test_run_path_key(&registration.run_directory) == reply_path_key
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
            let matches_current = stream_matches_current || !matched_current_rows.is_empty();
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
                    let active_call_still_open = has_current_call && !already_retired_current;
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
                                    || (row.summary.ended_at.is_some() && !active_call_still_open)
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
                            carried_run_dir_key: matches_carried.then_some(reply_path_key.clone()),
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
                        key,
                        item,
                        reply_run_id,
                        reply_path_key,
                        &earlier_rows,
                    ) {
                        CodexEarlierLocatorResolution::UnboundLocator {
                            execution_id,
                            locator_key,
                        } => CodexReusedTerminalOwnership::EarlierUnboundLocator {
                            execution_id,
                            locator_key,
                        },
                        _ => CodexReusedTerminalOwnership::Ambiguous,
                    }
                }
                (false, false)
                    if has_current_call
                        && stream_path_key.is_none()
                        && !launch_calls.has_handled_earlier_terminal(key, &reply_path_key) =>
                {
                    let Some(command) = item_command else {
                        return CodexReusedTerminalOwnership::Ambiguous;
                    };
                    let registration_proves_other_owner = find_test_run_registration(
                        &inner,
                        reply_run_id,
                    )
                    .is_some_and(|registration| {
                        registration.initiating_session_id != session
                            || test_run_path_key(&registration.run_directory) != reply_path_key
                            || registration.causal_binding.is_some()
                    });
                    let other_observation_owns_reply =
                        artifact_run_owned_by_observation(&inner, reply_run_id, &reply_path_key);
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
                    let earlier_row_matches_command = earlier_rows
                        .iter()
                        .any(|row| EngramHost::reported_command_matches_observation(command, row));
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
        // - If the current turn has no owner on this item ID at all, resolve
        //   uniquely against earlier executions (still refusing collisions).
        // - If the current call/item is ordinary (not selected), it cannot be a
        //   delayed mirror of an earlier selected launch; route it to the
        //   current generation unless an open ordinary carried check matches
        //   the same command, in which case scope settlement to the earlier
        //   execution so the running successor stays live.
        // - If the current call/item is selected, allow current-generation
        //   settlement only when no earlier row (open or settled) and no open
        //   carried check matches its command identity.
        if no_current_owner {
            return match resolve_codex_earlier_no_locator_locked(
                &inner,
                index,
                session,
                key,
                item,
                &earlier_rows,
            ) {
                CodexEarlierLocatorResolution::MatchedUniqueNoLocator { execution_id } => {
                    CodexReusedTerminalOwnership::EarlierUniqueNoLocator { execution_id }
                }
                _ => CodexReusedTerminalOwnership::Ambiguous,
            };
        }

        if has_current_call && let Some(command) = item.get("command").and_then(Value::as_str) {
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
                    key,
                    item,
                    &earlier_rows,
                ) {
                    CodexEarlierLocatorResolution::MatchedUniqueNoLocator { execution_id } => {
                        CodexReusedTerminalOwnership::EarlierUniqueNoLocator { execution_id }
                    }
                    _ => CodexReusedTerminalOwnership::Ambiguous,
                };
            }
            let earlier_matches_command = open_carried_matches_command
                || (current_is_selected
                    && earlier_rows
                        .iter()
                        .any(|row| EngramHost::reported_command_matches_observation(command, row)));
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
}
