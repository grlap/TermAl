// A check's end as its runtime reports it, and a Codex test still running
// when its turn closes, carried until that end is reported.
//
// Owns: reading a reported end off the state lock (`engram_read_check_end`)
// and recording it on the check it ends (`engram_record_check_end`), for a
// check ending in its turn and for a carried one alike; carrying, at a turn's
// close, a Codex test whose end has not been reported yet
// (`engram_carry_running_codex_checks`), since Codex reports a command's end
// when its process exits, tagged with the turn that started it, which may
// have closed by then; taking such a late end for the carried check whose
// runtime key it names (`note_engram_reported_end`); keeping each Codex test
// still running at its turn's close, carried or not, until its end is
// reported or its runtime is gone (`EngramRunningCodexTest`), and naming it
// to a check that starts in its worktree (`engram_carried_running_key`); and
// settling a carried test from that end (`engram_settle_reported_end`).
//
// Does not own: which late Codex events reach here (the Codex event
// handlers, through `EngramHost::codex_reported_end`), the carried checks'
// record, fence, credit and restart marker (carried.rs), or
// closing an unended check with outcome Unknown (lifecycle.rs).
//
// `engram_read_check_end` and `engram_record_check_end` were moved out of
// `note_engram_command_finished_with_capture` in lifecycle.rs,
// unchanged; the rest is new.

use crate::claude::EngramObservationProvenance;
use crate::codex::codex_execution_bound_to_other_directory;
#[cfg(test)]
use crate::codex::record_codex_terminal_observation_visit;
#[cfg(test)]
use crate::engram::check::engram_focused_stage_line_missing;
#[cfg(test)]
use crate::engram::check::engram_pipe_rejection;
use crate::engram::check::{EngramBuildDiagnostic, EngramBuildRejection, engram_build_completion};
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_check_command_like, engram_check_fingerprint,
    engram_check_result_lines, engram_check_showed_passing_tests, engram_observed_focused_launch,
    engram_path_key,
};
use crate::engram::check::{engram_focused_node_completion, engram_is_focused_node_check};
use crate::engram::check::{
    engram_launcher_output_ran_no_stage, engram_launcher_output_test_stages,
};
use crate::engram::declared_tests::{engram_declared_candidate, engram_declared_result};
use crate::engram::host_adapter::{EngramSessionState, sha256_hex};
use crate::engram::named_root::EngramRootCapture;
use crate::engram::turn_checks::carried::{
    ENGRAM_CHECK_CREDIT_LINE_PREFIX, EngramCarriedCheck, engram_carry_refusal,
    engram_launcher_words, engram_new_carried_check, engram_push_carried_check,
};
use crate::engram::turn_checks::claude_interference::engram_interference_tick;
use crate::engram::turn_checks::host::EngramHost;
use crate::engram::turn_checks::lifecycle::{
    EngramBasisCapture, EngramCapture, EngramTurnCheck, EngramTurnCheckEnd, EngramVerificationKind,
    engram_publish_check_notice, engram_registered_run_advice, engram_spawn_basis_capture,
    engram_unrecorded_check_line,
};
use crate::engram::turn_checks::reported_starts::explicit_command_id;
use crate::host_reads::capture_lifetime::CaptureLifetime;
use crate::session::RuntimeToken;
use crate::state::{AppState, SessionRecord};
use crate::test_run::{
    LauncherOutputOwner, TestRunCommandObservation, test_run_command_execution_id,
    test_run_path_key, test_run_runtime_identity,
};
use crate::wire::Agent;
use std::sync::Arc;

/// What a command's reported end says about the check it may end, read off
/// the state lock from its output, which can be long
/// (`engram_read_check_end`).
pub(crate) struct EngramEndReading {
    pub(crate) build_completion: Option<(
        EngramCommandExit,
        Vec<String>,
        Option<EngramBuildDiagnostic>,
    )>,
    pub(crate) node_completion: Option<(
        EngramCommandExit,
        Vec<String>,
        bool,
        Option<EngramBuildDiagnostic>,
    )>,
    #[cfg(test)]
    pub(crate) launcher_test_stages: Vec<String>,
    /// A launcher test's own terminal record says its run ran no stage
    /// (`engram_launcher_output_ran_no_stage`).
    pub(crate) launcher_ran_no_stage: bool,
    pub(crate) parsed: Option<(EngramCheckCommand, Vec<String>, bool)>,
}

/// Off-lock work still belongs to this exact grant, sequence and invocation.
pub(crate) fn engram_check_start_matches(
    check: &EngramTurnCheck,
    starting_check: Option<&EngramTurnCheck>,
) -> bool {
    starting_check.is_some_and(|start| {
        start.host_turn_ref == check.host_turn_ref
            && start.sequence == check.sequence
            && start.command == check.command
            && start.target == check.target
    })
}

/// The off-lock reading belongs to this exact start and names its command.
/// Qualified foreground ends require actual reported command text.
pub(crate) fn engram_check_end_matches(
    check: &EngramTurnCheck,
    reading: &EngramEndReading,
    starting_check: Option<&EngramTurnCheck>,
) -> bool {
    engram_check_start_matches(check, starting_check)
        && reading
            .parsed
            .as_ref()
            .is_some_and(|(finished, _, _)| finished == &check.command)
}

/// Reads, off the state lock, what the end of `command` with `output` and
/// `exit` says about `starting_check`, the check its key started, if one is
/// running: its result lines and the build or focused Node Test completion
/// of a check of either kind. Nothing is read when no check is running.
pub(crate) fn engram_read_check_end(
    starting_check: Option<&EngramTurnCheck>,
    session_id: &str,
    reported_command: Option<&str>,
    output: &str,
    exit: Option<EngramCommandExit>,
) -> EngramEndReading {
    // No command is different from a command that failed recognition. A
    // display title cannot satisfy the qualified completion association.
    let command = reported_command.unwrap_or("");
    let build_completion = starting_check
        .filter(|check| check.command.kind == EngramVerificationKind::Build)
        .map(|check| {
            if engram_check_command_like(command, &check.command).as_ref() != Some(&check.command) {
                (
                    EngramCommandExit::Unknown,
                    Vec::new(),
                    Some(EngramBuildDiagnostic::rejected(
                        exit.unwrap_or(EngramCommandExit::Unknown),
                        EngramBuildRejection::Association,
                    )),
                )
            } else {
                engram_build_completion(
                    check,
                    session_id,
                    output,
                    exit.unwrap_or(EngramCommandExit::Unknown),
                )
            }
        });
    let node_completion = starting_check
        .filter(|check| engram_is_focused_node_check(&check.command))
        .map(|check| {
            if engram_check_command_like(command, &check.command).as_ref() != Some(&check.command) {
                (EngramCommandExit::Unknown, Vec::new(), false, None)
            } else {
                engram_focused_node_completion(
                    check,
                    session_id,
                    output,
                    exit.unwrap_or(EngramCommandExit::Unknown),
                )
            }
        });
    // A launcher full gate's test stages are its own request record's,
    // read off the lock (`engram_launcher_output_test_stages`), for
    // whichever command the check's end is read as below.
    let launcher_test_stages =
        if starting_check.is_some_and(|check| check.command.kind == EngramVerificationKind::Test) {
            engram_launcher_output_test_stages(output)
        } else {
            Vec::new()
        };
    // Whether a launcher test's run ran no stage, by its own terminal record,
    // read off the lock too.
    let launcher_ran_no_stage = starting_check.is_some_and(|check| {
        check.command.kind == EngramVerificationKind::Test
            && engram_launcher_words(&check.command).is_some()
    }) && engram_launcher_output_ran_no_stage(output);
    let parsed = starting_check
        .and_then(|check| engram_check_command_like(command, &check.command))
        .map(|finished| {
            let result_lines = engram_check_result_lines(&finished.program, output);
            let showed_passing_tests =
                engram_check_showed_passing_tests(&finished, &result_lines, &launcher_test_stages);
            (finished, result_lines, showed_passing_tests)
        });
    EngramEndReading {
        build_completion,
        node_completion,
        #[cfg(test)]
        launcher_test_stages,
        launcher_ran_no_stage,
        parsed,
    }
}

/// Records on `check` its end, reported with `output` and `exit` and read as
/// `reading` while `starting_check` was the check its key started: its exit,
/// result lines and diagnostics, a closing snapshot of the worktree it ran in
/// taken now under `provenance`, and a declared check's artifact reading.
pub(crate) fn engram_record_check_end(
    check: &mut EngramTurnCheck,
    reading: EngramEndReading,
    starting_check: Option<&EngramTurnCheck>,
    #[cfg(test)] output: &str,
    exit: Option<EngramCommandExit>,
    runtime_output_cut: bool,
    workers: &Arc<std::sync::atomic::AtomicUsize>,
    provenance: EngramRootCapture,
    lifetime: &Arc<CaptureLifetime>,
    state: AppState,
    session: String,
) {
    let qualified_command_matches = engram_check_end_matches(check, &reading, starting_check);
    let EngramEndReading {
        build_completion,
        node_completion,
        ..
    } = reading;
    #[cfg(test)]
    let EngramEndReading {
        launcher_test_stages,
        launcher_ran_no_stage,
        parsed,
        ..
    } = reading;
    #[cfg(test)]
    let (mut result_lines, mut showed_passing_tests) = match parsed {
        Some((finished, result_lines, showed_passing_tests)) if finished == check.command => {
            (result_lines, showed_passing_tests)
        }
        // The end names another command than the check's start (a reused
        // key): the check's own command decides how its output reads.
        _ => {
            let result_lines = engram_check_result_lines(&check.command.program, output);
            let showed_passing_tests = engram_check_showed_passing_tests(
                &check.command,
                &result_lines,
                &launcher_test_stages,
            );
            (result_lines, showed_passing_tests)
        }
    };
    let same_start = starting_check.is_some_and(|start| {
        start.host_turn_ref == check.host_turn_ref
            && start.sequence == check.sequence
            && start.command == check.command
            && start.target == check.target
    });
    #[cfg(test)]
    let mut build_diagnostic = None;
    let check_exit = if check.command.literal_pipe && !qualified_command_matches {
        #[cfg(test)]
        {
            result_lines.clear();
            showed_passing_tests = false;
            let observed = exit.unwrap_or(EngramCommandExit::Unknown);
            build_diagnostic = Some(match check.command.kind {
                EngramVerificationKind::Test => EngramBuildDiagnostic::test_rejected(
                    observed,
                    EngramBuildRejection::Association,
                ),
                EngramVerificationKind::Build => {
                    EngramBuildDiagnostic::rejected(observed, EngramBuildRejection::Association)
                }
            });
        }
        EngramCommandExit::Unknown
    } else if let Some(completion) = node_completion.filter(|_| same_start) {
        #[cfg(test)]
        {
            result_lines = completion.1;
            showed_passing_tests = completion.2;
            build_diagnostic = completion.3;
        }
        completion.0
    } else if engram_is_focused_node_check(&check.command)
        || (check.command.literal_pipe
            && check.command.kind == EngramVerificationKind::Test
            && check.command.program == "node")
    {
        // A qualified launcher line must take the focused validator. No
        // generic stage/count record can substitute for a rejected argv or
        // missing focused completion.
        #[cfg(test)]
        {
            result_lines.clear();
            showed_passing_tests = false;
            if check.command.literal_pipe {
                build_diagnostic = Some(EngramBuildDiagnostic::test_rejected(
                    exit.unwrap_or(EngramCommandExit::Unknown),
                    EngramBuildRejection::Argv,
                ));
            }
        }
        EngramCommandExit::Unknown
    } else if let Some(completion) = build_completion.filter(|_| same_start) {
        #[cfg(test)]
        {
            result_lines = completion.1;
            build_diagnostic = completion.2;
        }
        completion.0
    } else if check.command.kind == EngramVerificationKind::Build {
        #[cfg(test)]
        {
            result_lines.clear();
            build_diagnostic = Some(EngramBuildDiagnostic::rejected(
                exit.unwrap_or(EngramCommandExit::Unknown),
                EngramBuildRejection::Association,
            ));
        }
        EngramCommandExit::Unknown
    } else if !check.command.simple && check.command.normalized.contains('|') {
        // Keep the observed command exit diagnostic, without lending a
        // pipeline/wrapper's status to the test or generic passing text.
        #[cfg(test)]
        {
            result_lines.clear();
            showed_passing_tests = false;
            build_diagnostic = Some(EngramBuildDiagnostic::test_rejected(
                exit.unwrap_or(EngramCommandExit::Unknown),
                engram_pipe_rejection(&check.command),
            ));
        }
        EngramCommandExit::Unknown
    } else {
        exit.unwrap_or(EngramCommandExit::Unknown)
    };
    let end_basis = if exit == Some(EngramCommandExit::NotFinished) {
        // A background run's result marks its launch; it is never
        // reported, so it takes no closing snapshot.
        EngramBasisCapture::settled(None)
    } else {
        // The worktree the check ran in, as its opening snapshot was.
        engram_spawn_basis_capture(
            check.target.basis_place(),
            workers,
            provenance,
            lifetime,
            state,
            session,
        )
    };
    // A declared check's declaration and artifact are read as its command
    // ends, on their own thread, like its closing snapshot.
    let declared = check
        .declared
        .as_deref()
        .filter(|_| check_exit != EngramCommandExit::NotFinished)
        .map(|binding| {
            let binding = binding.clone();
            EngramCapture::spawn(workers, lifetime, move || {
                engram_declared_result(&binding, check_exit)
            })
        });
    // Read from the lines this end keeps, so it names only what they show.
    #[cfg(test)]
    let focused_stage_line_missing = !showed_passing_tests
        && engram_focused_stage_line_missing(&check.command, &result_lines, &launcher_test_stages);
    check.ended_at = Some(engram_interference_tick());
    check.runtime_output_cut = runtime_output_cut;
    check.end = Some(EngramTurnCheckEnd {
        #[cfg(test)]
        exit: check_exit,
        #[cfg(test)]
        build_diagnostic,
        #[cfg(test)]
        result_lines,
        #[cfg(test)]
        showed_passing_tests,
        #[cfg(test)]
        focused_stage_line_missing,
        // Read for the check its key started; it holds for this one only
        // when this one is a launcher test too.
        #[cfg(test)]
        launcher_ran_no_stage: launcher_ran_no_stage
            && check.command.kind == EngramVerificationKind::Test
            && engram_launcher_words(&check.command).is_some(),
        end_basis,
        declared,
        still_running_started_at: None,
    });
}

/// Whether `check` was keyed by its own command line, as Codex keys a command
/// whose item has no id: such a key names no one run, so a later end under it
/// cannot be taken as this check's.
pub(crate) fn engram_check_key_is_its_line(check: &EngramTurnCheck) -> bool {
    check.keyed_by_line
        || engram_check_command_like(&check.key, &check.command).as_ref() == Some(&check.command)
}

/// At the close of a Codex session's turn, carries each of its checks whose
/// end has not been reported yet, keyed by its Codex item, when it can be
/// carried (`engram_carry_refusal`): Codex reports a command's end when its
/// process exits, which may be after the turn that started it closed. The
/// check then ends by that reported end (`note_engram_reported_end`) and is
/// settled at a later checkpoint on the same claim. Returns the lines for its
/// holder. Only a check of `host_turn_ref`, the grant whose turn closes, is
/// carried, as only its ends are taken in its turn; every check left behind
/// is closed with outcome Unknown by the caller (`engram_close_unended_checks`).
/// No other runtime's check is carried here.
pub(crate) fn engram_carry_running_codex_checks(
    record: &mut SessionRecord,
    host_turn_ref: &str,
    turn_generation: u64,
) -> Vec<String> {
    let mut lines = Vec::new();
    if record.session.agent != Agent::Codex {
        return lines;
    }
    // Every test of the grant still running, carried or not: refusing its
    // evidence does not end its process (`EngramRunningCodexTest`).
    if let Some(runtime) = record.runtime.runtime_token() {
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation,
        };
        let running = record
            .engram
            .active_turn_checks
            .iter()
            .filter(|check| {
                check.host_turn_ref == host_turn_ref
                    && check.end.is_none()
                    && !engram_check_key_is_its_line(check)
            })
            .map(|check| EngramRunningCodexTest {
                key: check.key.clone(),
                runtime: runtime.clone(),
                root_key: engram_path_key(&check.target.root),
                execution_id: Some(test_run_command_execution_id(
                    record,
                    &provenance,
                    &check.key,
                )),
            })
            .collect::<Vec<_>>();
        for test in running {
            engram_note_running_codex_test(&mut record.engram, test);
        }
    }
    let mut position = 0;
    while position < record.engram.active_turn_checks.len() {
        let check = &record.engram.active_turn_checks[position];
        if check.host_turn_ref != host_turn_ref
            || check.end.is_some()
            || engram_check_key_is_its_line(check)
            || engram_carry_refusal(record, check).is_some()
        {
            position += 1;
            continue;
        }
        // The runtime it runs under, whose exit closes it: without one, no
        // exit could, so it is not carried.
        if record.engram.work_binding.is_none() || record.engram.observed_source_root().is_none() {
            position += 1;
            continue;
        }
        let Some(runtime) = record.runtime.runtime_token() else {
            position += 1;
            continue;
        };
        #[cfg(test)]
        let binding = record
            .engram
            .work_binding
            .clone()
            .expect("running check has its original binding");
        #[cfg(test)]
        let root_generation = record
            .engram
            .observed_source_root()
            .expect("running check has its original root")
            .generation;
        let running = record.engram.active_turn_checks.remove(position);
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation,
        };
        let execution_id = Some(test_run_command_execution_id(
            record,
            &provenance,
            &running.key,
        ));
        lines.push(engram_carried_running_line(&running.command));
        let mut carried = engram_new_carried_check(
            #[cfg(test)]
            &binding,
            #[cfg(test)]
            root_generation,
            running,
            Some(runtime),
        );
        carried.execution_id = execution_id;
        lines.extend(engram_push_carried_check(record, carried));
    }
    lines
}

/// The line the holder of a Codex test carried at its turn's close gets. It
/// stays carried, however many turns pass, until Codex reports its end: no
/// other fact says its process is gone (Codex reports none for an agent's
/// exec session), so it is told as still running, with what that holds up
/// and how to end the wait.
fn engram_carried_running_line(command: &EngramCheckCommand) -> String {
    format!(
        "{ENGRAM_CHECK_CREDIT_LINE_PREFIX} a Codex test still running when its turn closed, \
         a {} {} (check {}), remains owned by its original turn until its end is reported. \
         It receives no credit from a successor turn. Later checks in its worktree remain \
         overlapped while it runs; stopping the session closes this observation with an \
         unknown outcome. Registered native verification uses its own immutable run record.",
        command.program,
        command.kind.label(),
        engram_check_fingerprint(command)
    )
}

/// The line the holder of a carried Codex test gets when the host restarts
/// before it is settled: closed with outcome Unknown, as a check whose end
/// was never reported is (`engram_close_unended_checks`). Whether its end had
/// been reported (`ended`) decides only what the line says happened.
pub(crate) fn engram_reported_end_lost_to_restart_line(
    command: &EngramCheckCommand,
    ended: bool,
) -> String {
    let cause = if ended {
        "its reported end was not settled before the host restarted"
    } else {
        "no end was reported for it before the host restarted"
    };
    engram_unrecorded_check_line(
        command,
        &format!(
            "{cause}, so it was closed with outcome Unknown and is not credited; {}",
            engram_registered_run_advice(command).unwrap_or("run it again to record it")
        ),
    )
}

/// The runtime `exited` of the session in `record` exited: no end can come
/// any more for a Codex test carried under it that is still waiting for one,
/// so each such test is closed with outcome Unknown, as a check whose end was
/// never reported is (`engram_close_unended_checks`), and its holder told. A
/// test whose end was already reported keeps it and is settled at the next
/// checkpoint on its claim as before; a test carried under another runtime of
/// the session, a newer one, is left alone, as is every launcher gate. Called
/// under the state lock, by the exit handler.
pub(crate) fn engram_close_reported_end_carries(record: &mut SessionRecord, exited: &RuntimeToken) {
    let session_id = record.session.id.clone();
    // Its tests no longer count as running: a stated limitation, since the
    // exit does not prove a child command ended (`EngramRunningCodexTest`).
    record
        .engram
        .running_codex_tests
        .retain(|running| &running.runtime != exited);
    let lines = engram_take_unended_carries(
        record,
        |carried| carried.runtime.as_ref() == Some(exited),
        "no end was reported for it before its runtime exited",
    );
    for line in lines {
        let line = engram_with_runtime_gone_caveat(&line, "exited");
        engram_publish_check_notice(
            &session_id,
            &mut record.engram,
            line,
            &mut std::io::stderr(),
        );
    }
}

/// Closes, with outcome Unknown, each Codex test of `record` carried until
/// its end is reported whose end can no longer reach the host: one still
/// waiting for its end, carried under a runtime that is no longer the
/// session's. The shared Codex router drops every event of a runtime that is
/// not the session's own, so once its runtime was stopped or replaced, no end
/// of such a test can arrive. A test whose end was reported is settled as
/// before. Returns the lines for its holder. Called under the state lock when
/// the session's runtime is cleared (`EngramHost::runtime_cleared`); every
/// checkpoint applies the same rule to each carried check in turn
/// (`engram_reported_end_stranded`, in `engram_take_settled_carried_checks`).
pub(crate) fn engram_take_stranded_reported_ends(record: &mut SessionRecord) -> Vec<String> {
    let current = record.runtime.runtime_token();
    // A stopped or replaced runtime's tests no longer count as running for
    // this session: a stated limitation, since a shared runtime outlives the
    // clear (`EngramRunningCodexTest`).
    record
        .engram
        .running_codex_tests
        .retain(|running| Some(&running.runtime) == current.as_ref());
    let carried = std::mem::take(&mut record.engram.carried_checks);
    let (closed, kept): (Vec<_>, Vec<_>) = carried
        .into_iter()
        .partition(|carried| engram_reported_end_stranded(carried, current.as_ref()));
    record.engram.carried_checks = kept;
    closed
        .iter()
        .map(|carried| engram_stranded_reported_end_line(&carried.check.command, current.as_ref()))
        .collect()
}

/// Whether `carried` is a Codex test still waiting for its end under a
/// runtime other than `current`, the session's: no end of it can reach the
/// host any more (`engram_take_stranded_reported_ends`).
fn engram_reported_end_stranded(
    carried: &EngramCarriedCheck,
    current: Option<&RuntimeToken>,
) -> bool {
    carried.ends_by_report && !carried.end_reported() && carried.runtime.as_ref() != current
}

/// The line closing a stranded carried Codex test with outcome Unknown;
/// `current`, the session's runtime now, tells whether its runtime was
/// cleared (none) or replaced (another).
fn engram_stranded_reported_end_line(
    command: &EngramCheckCommand,
    current: Option<&RuntimeToken>,
) -> String {
    engram_with_runtime_gone_caveat(
        &engram_closed_unended_carry_line(
            command,
            "no end can reach the host since its runtime was stopped or replaced",
        ),
        if current.is_none() {
            "cleared"
        } else {
            "replaced"
        },
    )
}

/// `line`, closing a carried Codex test still waiting for its end, with what
/// its runtime's going (`gone`: cleared, replaced or exited) does not prove:
/// the host stops counting the test as running, but its command may not have
/// ended, so a later check in its worktree may read what it still writes
/// (`EngramRunningCodexTest`).
fn engram_with_runtime_gone_caveat(line: &str, gone: &str) -> String {
    let line = line.strip_suffix('.').unwrap_or(line);
    format!(
        "{line}; its runtime was {gone}: this does not prove the command ended; a later \
         check in this worktree may read what it still writes."
    )
}

/// Takes out of `record` each Codex test carried until its end is reported
/// that is still waiting for its end and that `closes` selects, and returns
/// the line closing each with outcome Unknown because `why`.
fn engram_take_unended_carries(
    record: &mut SessionRecord,
    closes: impl Fn(&EngramCarriedCheck) -> bool,
    why: &str,
) -> Vec<String> {
    let carried = std::mem::take(&mut record.engram.carried_checks);
    let (closed, kept): (Vec<_>, Vec<_>) = carried
        .into_iter()
        .partition(|carried| carried.ends_by_report && !carried.end_reported() && closes(carried));
    record.engram.carried_checks = kept;
    closed
        .iter()
        .map(|carried| engram_closed_unended_carry_line(&carried.check.command, why))
        .collect()
}

/// The line closing a carried Codex test that never got its end with outcome
/// Unknown because `why`, in the words of a check whose end was never
/// reported (`engram_close_unended_checks`).
pub(crate) fn engram_closed_unended_carry_line(command: &EngramCheckCommand, why: &str) -> String {
    engram_unrecorded_check_line(
        command,
        &format!(
            "{why}, so it was closed with outcome Unknown and is not credited; {}",
            engram_registered_run_advice(command).unwrap_or("run it again to record it")
        ),
    )
}

/// A Codex test of a session still running when its turn closed, carried or
/// not (`EngramSessionState::running_codex_tests`): its Codex item key, the
/// runtime it runs under and the key of its worktree. It stands until its
/// end is reported under that key (`engram_forget_running_codex_test`) or
/// its runtime exits or is replaced; refusing, evicting or expiring its
/// carried evidence never removes it, since none of those ends its process.
///
/// Stated limitation: a runtime's exit, clear or replacement removes it
/// without proving its command ended. A shared Codex runtime's process
/// outlives a session's detach, and Stop interrupts only the active turn, not
/// a command left running from an earlier one; even a dedicated runtime's
/// exit can orphan the child. The host cannot observe either, so a later
/// check in its worktree may read what such a command still writes; the
/// holder is told so when a carried test is closed that way
/// (`engram_with_runtime_gone_caveat`). Keeping it instead would leave no release
/// but a host restart; ending such commands is a later change.
#[derive(Clone, Debug)]
pub(crate) struct EngramRunningCodexTest {
    pub(crate) key: String,
    pub(crate) runtime: RuntimeToken,
    pub(crate) root_key: String,
    pub(crate) execution_id: Option<String>,
}

/// Notes `test` as still running, replacing only an earlier marker for the
/// same execution (or an untagged marker under the same key) so a reused item
/// key in a later turn never erases a still-running earlier execution's
/// overlap marker. Nothing else bounds the record: a count, an age or a slot
/// limit would drop a test whose process may still write, which is what it is
/// kept against. It leaves only by its end or its runtime's going.
fn engram_note_running_codex_test(engram: &mut EngramSessionState, test: EngramRunningCodexTest) {
    engram.running_codex_tests.retain(|running| {
        running.key != test.key
            || match (
                running.execution_id.as_deref(),
                test.execution_id.as_deref(),
            ) {
                (Some(existing), Some(incoming)) => existing != incoming,
                _ => false,
            }
    });
    engram.running_codex_tests.push(test);
}

/// The Codex test running under the item key `key` (and, when known, exact
/// `execution_id`) ended: it overlaps nothing that starts after. Returns
/// whether any marker was removed.
pub(crate) fn engram_forget_running_codex_test_for_execution(
    engram: &mut EngramSessionState,
    key: &str,
    execution_id: Option<&str>,
) -> bool {
    let before = engram.running_codex_tests.len();
    engram.running_codex_tests.retain(|running| {
        if running.key != key {
            return true;
        }
        match execution_id {
            Some(target) => running.execution_id.as_deref() != Some(target),
            None => false,
        }
    });
    engram.running_codex_tests.len() != before
}

/// The runtime key of a Codex test of this session still running when its
/// turn closed, under `current`, the session's runtime, in the worktree whose
/// path key is `root_key`, other than `starting`, the key of the check that
/// starts (or with a distinct `starting_execution_id` when Codex reuses the
/// item key in a later turn): it is still running there, so that check is
/// overlapped by it, as by a command still running in its turn
/// (`note_engram_command_started`), whether or not its evidence is still
/// carried. A test whose end was reported, or whose runtime is gone, overlaps
/// nothing that starts after.
pub(crate) fn engram_carried_running_key_for_execution(
    engram: &EngramSessionState,
    current: Option<&RuntimeToken>,
    root_key: &str,
    starting: &str,
    starting_execution_id: Option<&str>,
) -> Option<String> {
    engram
        .running_codex_tests
        .iter()
        .find(|running| {
            Some(&running.runtime) == current
                && running.root_key == root_key
                && (running.key != starting
                    || starting_execution_id.is_some_and(|starting_exec| {
                        running
                            .execution_id
                            .as_deref()
                            .is_some_and(|running_exec| running_exec != starting_exec)
                    }))
        })
        .map(|running| running.key.clone())
}

#[cfg(test)]
pub(crate) fn engram_carried_running_key(
    engram: &EngramSessionState,
    current: Option<&RuntimeToken>,
    root_key: &str,
    starting: &str,
) -> Option<String> {
    engram_carried_running_key_for_execution(engram, current, root_key, starting, None)
}

/// Whether `carried` waits for the end reported under the runtime key `key`.
fn engram_carried_awaits_report(carried: &EngramCarriedCheck, key: &str) -> bool {
    carried.ends_by_report && carried.check.key == key && carried.check.end.is_none()
}

/// The provenance a carried check's closing snapshot is stamped with: that of
/// its opening snapshot, so the two compare as one root identity. Unconfirmed
/// when the opening snapshot is not ready now, which refuses the check.
fn engram_carried_start_provenance(check: &EngramTurnCheck) -> EngramRootCapture {
    match check.start_basis.wait_until(std::time::Instant::now()) {
        Some(Some(start)) => match (start.source_root_generation, start.source_root_state) {
            (Some(generation), Some(state)) => EngramRootCapture::Recorded {
                generation,
                state,
                workspace_id: start.workspace_id.clone(),
            },
            (None, None) => EngramRootCapture::Unnamed,
            _ => EngramRootCapture::Unconfirmed,
        },
        _ => EngramRootCapture::Unconfirmed,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ReportedEndTargetFilter<'a> {
    /// No locator on the wire; match by command identity within non-excluded
    /// generations.
    ByCommand,
    /// Locator on the wire matched specific open target(s); never wildcard
    /// either half when its match is `None`. When `execution_id` is `None` and
    /// `allow_unbound_observation` is true (carried check matched the locator
    /// and no settled observation already owns it), an unbound open
    /// observation matching the command may settle with it, while any
    /// observation already bound to another run directory is still rejected.
    /// Likewise, when `carried_run_dir_key` is `None` and
    /// `allow_unbound_carried` is true (the locator resolved to an open
    /// earlier observation, and production report-ended Codex carried checks
    /// keep `run_directory: None`), an unbound carried check matching key and
    /// command identity may settle with it (refusing if multiple match).
    ByLocator {
        execution_id: Option<&'a str>,
        carried_run_dir_key: Option<&'a str>,
        locator_key: &'a str,
        allow_unbound_observation: bool,
        allow_unbound_carried: bool,
    },
    /// First-time unbound locator on the wire; never match an observation or
    /// carried check already bound to a different run directory.
    ByUnboundLocator {
        execution_id: Option<&'a str>,
        locator_key: &'a str,
    },
    /// Outputless (no-RUN) terminal on a key involving selected ownership
    /// that uniquely resolved to a single execution (counting settled rows);
    /// settle only that exact execution and never fall back to ambient/key.
    ByExecution { execution_id: Option<&'a str> },
}

/// Outcome of handing a provider-reported late Codex command terminal to the
/// Engram host. `consumed_terminal` is true only when a real terminal actually
/// closed an observation, carried check, pending artifact-settled execution, or
/// running-test marker — never on a `NotFinished` snapshot or unmatched frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexReportedEndOutcome {
    pub(crate) taken_carried: bool,
    pub(crate) consumed_terminal: bool,
}

fn carried_matches_target_filter(
    inner: &crate::state::StateInner,
    session_id: &str,
    carried: &EngramCarriedCheck,
    target_filter: ReportedEndTargetFilter<'_>,
) -> bool {
    match target_filter {
        ReportedEndTargetFilter::ByCommand => true,
        ReportedEndTargetFilter::ByLocator {
            execution_id,
            carried_run_dir_key,
            allow_unbound_carried,
            ..
        } => {
            if let Some(expected) = carried_run_dir_key {
                carried
                    .run_directory
                    .as_ref()
                    .is_some_and(|dir| test_run_path_key(&dir.to_string_lossy()) == expected)
            } else if allow_unbound_carried {
                carried.run_directory.is_none()
                    && execution_id.is_some_and(|expected_exec| {
                        carried.execution_id.as_deref() == Some(expected_exec)
                    })
            } else {
                false
            }
        }
        ReportedEndTargetFilter::ByUnboundLocator {
            execution_id,
            locator_key,
        } => {
            carried
                .run_directory
                .as_ref()
                .is_none_or(|dir| test_run_path_key(&dir.to_string_lossy()) == locator_key)
                && execution_id.is_none_or(|only| {
                    !codex_execution_bound_to_other_directory(inner, session_id, only, locator_key)
                })
                && carried.execution_id.as_deref().is_none_or(|carried_exec| {
                    execution_id.is_none_or(|only| carried_exec == only)
                        && !codex_execution_bound_to_other_directory(
                            inner,
                            session_id,
                            carried_exec,
                            locator_key,
                        )
                })
        }
        ReportedEndTargetFilter::ByExecution { execution_id } => match execution_id {
            Some(expected_exec) => carried
                .execution_id
                .as_deref()
                .is_none_or(|carried_exec| carried_exec == expected_exec),
            None => carried.execution_id.is_none(),
        },
    }
}

fn engram_forget_uncarried_running_codex_tests_locked(
    inner: &mut crate::state::StateInner,
    index: usize,
    session_id: &str,
    key: &str,
    target_execution_id: Option<&str>,
    exclude_turn_generation: Option<u64>,
) -> bool {
    if !inner.sessions[index]
        .engram
        .running_codex_tests
        .iter()
        .any(|running| running.key == key)
    {
        return false;
    }
    if let Some(target_exec) = target_execution_id {
        return engram_forget_running_codex_test_for_execution(
            &mut inner.sessions[index].engram,
            key,
            Some(target_exec),
        );
    }
    let record = &inner.sessions[index];
    let excluded_exec = exclude_turn_generation.and_then(|excluded_gen| {
        let token = record.runtime.runtime_token()?;
        let provenance = EngramObservationProvenance::Runtime {
            token,
            turn_generation: excluded_gen,
        };
        Some(test_run_command_execution_id(record, &provenance, key))
    });
    let open_carried_execs: std::collections::HashSet<String> = record
        .engram
        .carried_checks
        .iter()
        .filter(|carried| engram_carried_awaits_report(carried, key))
        .filter_map(|carried| carried.execution_id.clone())
        .collect();
    let runtime = test_run_runtime_identity(record, &EngramObservationProvenance::Ambient);
    let tool = sha256_hex(key.as_bytes());
    let bucket = (Some(session_id.to_owned()), runtime, tool);
    let open_obs_execs: std::collections::HashSet<String> = inner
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
                && row.runtime_identity == bucket.1
                && row.tool_identity == bucket.2
                && row.summary.ended_at.is_none()
        })
        .map(|row| row.execution_id.clone())
        .collect();
    let before = inner.sessions[index].engram.running_codex_tests.len();
    inner.sessions[index]
        .engram
        .running_codex_tests
        .retain(|running| {
            if running.key != key {
                return true;
            }
            let Some(exec_id) = running.execution_id.as_deref() else {
                return false;
            };
            excluded_exec.as_deref() == Some(exec_id)
                || open_carried_execs.contains(exec_id)
                || open_obs_execs.contains(exec_id)
        });
    inner.sessions[index].engram.running_codex_tests.len() != before
}

pub(crate) struct ReportedCommandIdentity {
    pub(crate) recognized_fingerprint: Option<String>,
    pub(crate) declared_fingerprint: Option<String>,
    pub(crate) normalized_tokens: String,
    pub(crate) normalized_fingerprint: String,
}

pub(crate) fn reported_command_identity(command: &str) -> ReportedCommandIdentity {
    let recognized = EngramHost::recognized_check(command)
        .or_else(|| engram_observed_focused_launch(command, &EngramObservationProvenance::Ambient));
    let recognized_fingerprint = recognized.as_ref().map(engram_check_fingerprint);
    let declared_fingerprint = recognized
        .is_none()
        .then(|| {
            engram_declared_candidate(command).map(|(named, _)| engram_check_fingerprint(&named))
        })
        .flatten();
    let normalized_tokens = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized_fingerprint = sha256_hex(normalized_tokens.as_bytes());
    ReportedCommandIdentity {
        recognized_fingerprint,
        declared_fingerprint,
        normalized_tokens,
        normalized_fingerprint,
    }
}

pub(crate) fn reported_command_matches_observation(
    command: &str,
    identity: &ReportedCommandIdentity,
    row: &TestRunCommandObservation,
) -> bool {
    if row.declared_artifact.is_some() {
        return identity
            .declared_fingerprint
            .as_deref()
            .is_some_and(|fp| row.command_fingerprint == fp);
    }
    if let Some(fp) = identity.recognized_fingerprint.as_deref() {
        return row.command_fingerprint == fp;
    }
    if row.command_fingerprint == identity.normalized_fingerprint {
        return true;
    }
    row.summary.command.as_ref().is_some_and(|argv| {
        !row.summary.command_truncated
            && command
                .split_whitespace()
                .eq(argv.iter().map(String::as_str))
    })
}

pub(crate) fn reported_command_matches_carried(
    identity: &ReportedCommandIdentity,
    carried: &EngramCarriedCheck,
) -> bool {
    let expected_fp = engram_check_fingerprint(&carried.check.command);
    if carried.check.declared.is_some() {
        return identity
            .declared_fingerprint
            .as_deref()
            .is_some_and(|fp| expected_fp == fp);
    }
    if let Some(fp) = identity.recognized_fingerprint.as_deref() {
        return expected_fp == fp;
    }
    expected_fp == identity.normalized_fingerprint
        || carried.check.command.normalized == identity.normalized_tokens
}

impl AppState {
    /// Codex reported, for `session_id`'s thread, the end of the command its
    /// item `key` names, `command` with `output` and `exit`, whichever turn
    /// it names. A Codex test still running under that key since its turn
    /// closed runs no more, carried or not (`EngramRunningCodexTest`). When
    /// it ends a Codex test of this session carried
    /// since its turn closed (`engram_carry_running_codex_checks`), the end
    /// is recorded on it, its closing snapshot taken now, and the command no
    /// longer counts as running; the test is then settled at a later
    /// checkpoint on its claim. Returns whether it ended one; any other late
    /// end is left as it was, dropped.
    pub(crate) fn note_engram_reported_end(
        &self,
        session_id: &str,
        key: &str,
        command: &str,
        output: &str,
        exit: EngramCommandExit,
    ) -> bool {
        self.note_engram_reported_end_with_settlement(
            session_id,
            key,
            command,
            output,
            exit,
            #[cfg(test)]
            || {},
        )
    }

    pub(crate) fn note_engram_reported_end_with_settlement(
        &self,
        session_id: &str,
        key: &str,
        command: &str,
        output: &str,
        exit: EngramCommandExit,
        #[cfg(test)] after_observation_end: impl FnOnce(),
    ) -> bool {
        self.note_engram_reported_end_with_settlement_excluding(
            session_id,
            key,
            command,
            output,
            exit,
            None,
            ReportedEndTargetFilter::ByCommand,
            true,
            #[cfg(test)]
            after_observation_end,
        )
        .taken_carried
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_engram_reported_end_with_settlement_excluding(
        &self,
        session_id: &str,
        key: &str,
        command: &str,
        output: &str,
        exit: EngramCommandExit,
        exclude_turn_generation: Option<u64>,
        target_filter: ReportedEndTargetFilter<'_>,
        allow_forget_uncarried_running: bool,
        #[cfg(test)] after_observation_end: impl FnOnce(),
    ) -> CodexReportedEndOutcome {
        if exit == EngramCommandExit::NotFinished {
            return CodexReportedEndOutcome::default();
        }
        let command_identity = reported_command_identity(command);
        let use_targeted_selection = exclude_turn_generation.is_some()
            || !matches!(target_filter, ReportedEndTargetFilter::ByCommand);
        let locator_execution_id = match target_filter {
            ReportedEndTargetFilter::ByLocator { execution_id, .. }
            | ReportedEndTargetFilter::ByExecution { execution_id } => execution_id,
            _ => None,
        };
        let (
            launcher_outputs,
            non_excluded_provenance,
            selected_observation_id,
            artifact_settled_target_exec_id,
            selected_carried_identity,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(i) = inner.find_session_index(session_id) else {
                return CodexReportedEndOutcome::default();
            };
            let record = &inner.sessions[i];
            if use_targeted_selection {
                let runtime =
                    test_run_runtime_identity(record, &EngramObservationProvenance::Ambient);
                let tool = sha256_hex(key.as_bytes());
                let only_exec_id = match target_filter {
                    ReportedEndTargetFilter::ByLocator { execution_id, .. }
                    | ReportedEndTargetFilter::ByUnboundLocator { execution_id, .. }
                    | ReportedEndTargetFilter::ByExecution { execution_id } => execution_id,
                    ReportedEndTargetFilter::ByCommand => None,
                };
                // Filter cheap identity, liveness, and command-match predicates
                // FIRST (and use direct O(1) lookup whenever an execution ID is
                // known) so unrelated observations never trigger registration
                // scans under the shared state lock.
                let row_eligible = |row: &crate::test_run::TestRunCommandObservation| -> bool {
                    row.summary.owner_session_id.as_deref() == Some(session_id)
                        && row.runtime_identity == runtime
                        && row.tool_identity == tool
                        && row.summary.ended_at.is_none()
                        && exclude_turn_generation
                            .is_none_or(|excluded| row.turn_generation != excluded)
                        && record
                            .pending_launcher_outputs
                            .get(&row.execution_id)
                            .map(|output| output.owner)
                            != Some(LauncherOutputOwner::CodexItem)
                        && reported_command_matches_observation(command, &command_identity, row)
                        && match target_filter {
                            ReportedEndTargetFilter::ByCommand => true,
                            ReportedEndTargetFilter::ByLocator {
                                execution_id,
                                locator_key,
                                allow_unbound_observation,
                                ..
                            } => {
                                if let Some(only) = execution_id {
                                    row.execution_id == only
                                } else if allow_unbound_observation {
                                    !codex_execution_bound_to_other_directory(
                                        &inner,
                                        session_id,
                                        &row.execution_id,
                                        locator_key,
                                    )
                                } else {
                                    false
                                }
                            }
                            ReportedEndTargetFilter::ByUnboundLocator {
                                execution_id,
                                locator_key,
                            } => {
                                execution_id.is_none_or(|only| row.execution_id == only)
                                    && !codex_execution_bound_to_other_directory(
                                        &inner,
                                        session_id,
                                        &row.execution_id,
                                        locator_key,
                                    )
                            }
                            ReportedEndTargetFilter::ByExecution { execution_id } => {
                                execution_id.is_some_and(|only| row.execution_id == only)
                            }
                        }
                };
                let matching_obs: Vec<(String, u64)> = if let Some(only) = only_exec_id {
                    inner
                        .test_run_observations
                        .get(only)
                        .into_iter()
                        .inspect(|_| {
                            #[cfg(test)]
                            record_codex_terminal_observation_visit();
                        })
                        .filter(|row| row_eligible(row))
                        .map(|row| (row.execution_id.clone(), row.turn_generation))
                        .collect()
                } else {
                    let bucket = (Some(session_id.to_owned()), runtime.clone(), tool.clone());
                    inner
                        .test_run_observations
                        .index()
                        .runtime_tool(&bucket)
                        .filter_map(|key| inner.test_run_observations.get(key))
                        .inspect(|_| {
                            #[cfg(test)]
                            record_codex_terminal_observation_visit();
                        })
                        .filter(|row| row_eligible(row))
                        .map(|row| (row.execution_id.clone(), row.turn_generation))
                        .collect()
                };
                if matching_obs.len() > 1 {
                    return CodexReportedEndOutcome::default();
                }
                let selected_obs = matching_obs.into_iter().next();
                // An artifact scan (`artifacts.rs`) may have already set
                // `summary.ended_at` before the first provider terminal arrives.
                // Recognize that exact execution so pending carry/marker state
                // closes once without overwriting the settled artifact verdict.
                let artifact_settled_target_exec_id = if selected_obs.is_none()
                    && let Some(exec_id) = locator_execution_id
                    && !record.engram.has_consumed_codex_terminal(exec_id)
                    && inner.test_run_observations.get(exec_id).is_some_and(|row| {
                        row.summary.owner_session_id.as_deref() == Some(session_id)
                            && row.runtime_identity == runtime
                            && row.tool_identity == tool
                            && row.summary.ended_at.is_some()
                            && exclude_turn_generation
                                .is_none_or(|excluded| row.turn_generation != excluded)
                            && reported_command_matches_observation(command, &command_identity, row)
                    }) {
                    Some(exec_id.to_owned())
                } else {
                    None
                };
                let matching_carried: Vec<(String, usize)> = record
                    .engram
                    .carried_checks
                    .iter()
                    .filter(|carried| {
                        engram_carried_awaits_report(carried, key)
                            && reported_command_matches_carried(&command_identity, carried)
                            && carried_matches_target_filter(
                                &inner,
                                session_id,
                                carried,
                                target_filter,
                            )
                            && selected_obs.as_ref().is_none_or(|(obs_exec, _)| {
                                carried
                                    .execution_id
                                    .as_deref()
                                    .is_none_or(|carried_exec| carried_exec == obs_exec)
                            })
                    })
                    .map(|carried| (carried.check.host_turn_ref.clone(), carried.check.sequence))
                    .collect();
                if matching_carried.len() > 1 {
                    return CodexReportedEndOutcome::default();
                }
                let selected_carried = matching_carried.into_iter().next();
                let has_other_open_carried = record.engram.carried_checks.iter().any(|carried| {
                    engram_carried_awaits_report(carried, key)
                        && selected_carried
                            .as_ref()
                            .is_none_or(|(host_turn_ref, sequence)| {
                                carried.check.host_turn_ref != *host_turn_ref
                                    || carried.check.sequence != *sequence
                            })
                });
                if selected_obs.is_none() && selected_carried.is_none() {
                    if let Some(exec_id) = artifact_settled_target_exec_id {
                        let pending_outputs = if inner.sessions[i]
                            .pending_launcher_outputs
                            .contains_key(&exec_id)
                        {
                            vec![exec_id.clone()]
                        } else {
                            Vec::new()
                        };
                        let forgot = engram_forget_running_codex_test_for_execution(
                            &mut inner.sessions[i].engram,
                            key,
                            Some(&exec_id),
                        );
                        if forgot || !pending_outputs.is_empty() {
                            inner.sessions[i]
                                .engram
                                .mark_codex_terminal_consumed(&exec_id);
                            drop(inner);
                            self.finish_launcher_outputs(session_id, pending_outputs);
                            return CodexReportedEndOutcome {
                                taken_carried: false,
                                consumed_terminal: true,
                            };
                        }
                        return CodexReportedEndOutcome::default();
                    }
                    if allow_forget_uncarried_running
                        && !has_other_open_carried
                        && command_identity.recognized_fingerprint.is_some()
                        && !matches!(
                            target_filter,
                            ReportedEndTargetFilter::ByUnboundLocator { .. }
                        )
                    {
                        let forgot = engram_forget_uncarried_running_codex_tests_locked(
                            &mut inner,
                            i,
                            session_id,
                            key,
                            locator_execution_id,
                            exclude_turn_generation,
                        );
                        if forgot && let Some(exec_id) = locator_execution_id {
                            inner.sessions[i]
                                .engram
                                .mark_codex_terminal_consumed(exec_id);
                        }
                        return CodexReportedEndOutcome {
                            taken_carried: false,
                            consumed_terminal: forgot,
                        };
                    }
                    return CodexReportedEndOutcome::default();
                }
                let non_excluded_provenance = selected_obs.as_ref().and_then(|(_, turn_gen)| {
                    record.runtime.runtime_token().map(|token| {
                        EngramObservationProvenance::Runtime {
                            token,
                            turn_generation: *turn_gen,
                        }
                    })
                });
                let selected_obs_id = selected_obs.map(|(exec_id, _)| exec_id);
                let output_exec_id = selected_obs_id
                    .as_ref()
                    .or(artifact_settled_target_exec_id.as_ref());
                let launcher_outputs = if let Some(exec_id) = output_exec_id
                    && record.pending_launcher_outputs.contains_key(exec_id)
                {
                    vec![exec_id.clone()]
                } else {
                    Vec::new()
                };
                (
                    launcher_outputs,
                    non_excluded_provenance,
                    selected_obs_id,
                    artifact_settled_target_exec_id,
                    selected_carried,
                )
            } else {
                let launcher_outputs = Self::pending_launcher_outputs_locked(
                    &inner,
                    i,
                    &EngramObservationProvenance::Ambient,
                    key,
                );
                (launcher_outputs, None, None, None, None)
            }
        };
        let ended_obs_ids = if !use_targeted_selection || selected_observation_id.is_some() {
            self.settle_reported_test_observation_excluding(
                session_id,
                key,
                command,
                exit,
                exclude_turn_generation,
                selected_observation_id.as_deref(),
                #[cfg(test)]
                after_observation_end,
            )
        } else {
            Vec::new()
        };
        if !use_targeted_selection {
            self.observe_test_command_artifact(
                session_id,
                &EngramObservationProvenance::Ambient,
                key,
                command,
                output,
                false,
            );
        } else if let Some(provenance) = non_excluded_provenance.as_ref() {
            self.observe_test_command_artifact(session_id, provenance, key, command, output, false);
        }
        self.finish_launcher_outputs(session_id, launcher_outputs);
        // The output is read off the lock, for a carried test only.
        let (started, started_execution_id, forgot_running) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return CodexReportedEndOutcome {
                    taken_carried: false,
                    consumed_terminal: !ended_obs_ids.is_empty(),
                };
            };
            for exec_id in &ended_obs_ids {
                inner.sessions[index]
                    .engram
                    .mark_codex_terminal_consumed(exec_id);
            }
            let started_pair =
                if let Some((ref host_turn_ref, sequence)) = selected_carried_identity {
                    inner.sessions[index]
                        .engram
                        .carried_checks
                        .iter()
                        .find(|carried| {
                            engram_carried_awaits_report(carried, key)
                                && carried.check.host_turn_ref == *host_turn_ref
                                && carried.check.sequence == sequence
                                && reported_command_matches_carried(&command_identity, carried)
                                && carried_matches_target_filter(
                                    &inner,
                                    session_id,
                                    carried,
                                    target_filter,
                                )
                        })
                        .map(|carried| (carried.check.clone(), carried.execution_id.clone()))
                } else if !use_targeted_selection {
                    inner.sessions[index]
                        .engram
                        .carried_checks
                        .iter()
                        .find(|carried| engram_carried_awaits_report(carried, key))
                        .map(|carried| (carried.check.clone(), carried.execution_id.clone()))
                } else {
                    None
                };
            let (started, started_exec_id) = match started_pair {
                Some((check, exec_id)) => (Some(check), exec_id),
                None => (None, None),
            };
            let exact_exec_id = selected_observation_id
                .as_deref()
                .or(artifact_settled_target_exec_id.as_deref())
                .or(started_exec_id.as_deref())
                .or(locator_execution_id)
                .or_else(|| (ended_obs_ids.len() == 1).then(|| ended_obs_ids[0].as_str()));
            let has_other_open_carried =
                inner.sessions[index]
                    .engram
                    .carried_checks
                    .iter()
                    .any(|carried| {
                        engram_carried_awaits_report(carried, key)
                            && started.as_ref().is_none_or(|matched| {
                                carried.check.host_turn_ref != matched.host_turn_ref
                                    || carried.check.sequence != matched.sequence
                            })
                    });
            // Its process ended, whether or not its evidence is still carried.
            // Scope forgetting to the resolved execution so another execution
            // reusing the same key keeps its overlap marker intact.
            let forgot = if let Some(exec_id) = exact_exec_id {
                engram_forget_running_codex_test_for_execution(
                    &mut inner.sessions[index].engram,
                    key,
                    Some(exec_id),
                )
            } else if (allow_forget_uncarried_running || started.is_some())
                && !has_other_open_carried
            {
                engram_forget_uncarried_running_codex_tests_locked(
                    &mut inner,
                    index,
                    session_id,
                    key,
                    None,
                    exclude_turn_generation,
                )
            } else {
                false
            };
            if started.is_none()
                && (!ended_obs_ids.is_empty() || forgot)
                && let Some(exec_id) = exact_exec_id
            {
                inner.sessions[index]
                    .engram
                    .mark_codex_terminal_consumed(exec_id);
            }
            (started, started_exec_id, forgot)
        };
        let Some(started) = started else {
            return CodexReportedEndOutcome {
                taken_carried: false,
                consumed_terminal: !ended_obs_ids.is_empty() || forgot_running,
            };
        };
        let reading = engram_read_check_end(
            Some(&started),
            session_id,
            Some(command),
            output,
            Some(exit),
        );
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return CodexReportedEndOutcome {
                taken_carried: false,
                consumed_terminal: !ended_obs_ids.is_empty() || forgot_running,
            };
        };
        let Some(carried_pos) =
            inner.sessions[index]
                .engram
                .carried_checks
                .iter()
                .position(|carried| {
                    engram_carried_awaits_report(carried, key)
                        && carried.check.host_turn_ref == started.host_turn_ref
                        && carried.check.sequence == started.sequence
                        && (!use_targeted_selection
                            || (reported_command_matches_carried(&command_identity, carried)
                                && carried_matches_target_filter(
                                    &inner,
                                    session_id,
                                    carried,
                                    target_filter,
                                )))
                })
        else {
            return CodexReportedEndOutcome {
                taken_carried: false,
                consumed_terminal: !ended_obs_ids.is_empty() || forgot_running,
            };
        };
        let reported_provider = inner.sessions[index].session.agent;
        let reported_runtime = inner.sessions[index].engram.carried_checks[carried_pos]
            .runtime
            .clone();
        let carried_execution_id = inner.sessions[index].engram.carried_checks[carried_pos]
            .execution_id
            .clone();
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let workers = record.engram.capture_workers.clone();
        let engram = &mut record.engram;
        let carried = &mut engram.carried_checks[carried_pos];
        let provenance = engram_carried_start_provenance(&carried.check);
        engram_record_check_end(
            &mut carried.check,
            reading,
            Some(&started),
            #[cfg(test)]
            output,
            Some(exit),
            false,
            &workers,
            provenance,
            &self.capture_lifetime,
            self.clone(),
            session_id.to_owned(),
        );
        carried.terminal_at = Some(engram_interference_tick());
        let consumed_exec_id = selected_observation_id
            .or(artifact_settled_target_exec_id)
            .or(started_execution_id)
            .or_else(|| carried.execution_id.clone())
            .or_else(|| locator_execution_id.map(str::to_owned));
        if let Some(exec_id) = consumed_exec_id.as_deref() {
            engram.mark_codex_terminal_consumed(exec_id);
        }
        let removed_live_worktree = if exclude_turn_generation.is_none() {
            engram.running_command_keys.remove(key);
            engram.evicted_running_command_keys.remove(key);
            engram.running_command_started_at.remove(key);
            engram.withheld_command_keys.remove(key);
            engram.finish_uncredited_command_notice_owner(key);
            engram.pending_detached_launcher_notices.remove(key);
            let before_len = engram.running_command_worktrees.len();
            engram
                .running_command_worktrees
                .retain(|(running, _)| running != key);
            engram.running_command_worktrees.len() != before_len
        } else {
            false
        };
        inner.engram_reported_command_starts.settle_carried_match(
            session_id,
            reported_provider,
            reported_runtime,
            key,
            explicit_command_id(key, Some(key)),
            carried_execution_id.as_deref(),
            exclude_turn_generation,
            removed_live_worktree,
        );
        CodexReportedEndOutcome {
            taken_carried: true,
            consumed_terminal: true,
        }
    }
}
