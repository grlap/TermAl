// Ordinary command start/end facts, source snapshots, overlap fences and
// runtime provenance. Generic observations remain uncredited; explicit native
// registration owns verification evidence and its producer receipts.

use crate::claude::{
    ClaudeHazardCause, ClaudeObservationDisposition, ClaudeWorkOrigin, EngramObservationProvenance,
    claude_exclude_observation, claude_observation_disposition,
};
use crate::engram::check::engram_launcher_output_ran_no_stage;
#[cfg(test)]
use crate::engram::check::{EngramBuildDiagnostic, engram_build_toolchain_command};
use crate::engram::check::{
    EngramCheckCommand, EngramCheckTarget, EngramCommandExit, EngramShellDialect,
    EngramShellDirectory, EngramShellMove, engram_absolute_launcher_script_root,
    engram_check_command, engram_check_command_in, engram_check_command_like,
    engram_check_fingerprint, engram_check_worktree_from, engram_command_directories,
    engram_detached_focused_writer, engram_exact_path_key, engram_has_absolute_launcher_script,
    engram_launcher_observation_worktree, engram_launcher_writer_worktree,
    engram_local_project_root, engram_note_shell_move, engram_observed_check_root,
    engram_observed_focused_launch, engram_one_call_prefix, engram_path_key,
    engram_possible_absolute_launchers, engram_project_launcher_worktree,
    engram_resolve_shell_move, engram_settle_shell_move, engram_shell_move, engram_shell_position,
    engram_unwrap_shell_command, engram_worktree_root, engram_worktree_root_path,
    engram_wrapper_sets_directory,
};
use crate::engram::check::{
    EngramNearMiss, EngramUncreditedLine, engram_check_command_outcome, engram_embedded_test,
    engram_unassociated_launch_remedy, engram_uncredited_test_line_for_agent,
};
#[cfg(test)]
use crate::engram::check::{engram_cargo_toolchain_selector, engram_toolchain_label};
use crate::engram::check::{
    engram_focused_launcher_kind_for_command, engram_unsupported_focused_feedback_with,
};
#[cfg(test)]
use crate::engram::declared_tests::EngramDeclaredArtifactFormat;
use crate::engram::declared_tests::engram_write_declared_diagnostic;
use crate::engram::declared_tests::{
    EngramDeclaredBinding, engram_declared_candidate, engram_declared_start, engram_declared_words,
};
use crate::engram::declared_tests::{
    EngramDeclaredResult, EngramTrxVerdict, engram_declared_outcome, engram_declared_result,
};
use crate::engram::host_adapter::{
    ENGRAM_WORK_BINDING_COMMAND_TIMEOUT, EngramExecutionOutcome, EngramExecutionSourceBasis,
    EngramSessionState, sha256_hex,
};
use crate::engram::named_root::{EngramRootCapture, engram_turn_root_capture_locked};
#[cfg(test)]
use crate::engram::source::SourceTestClock;
use crate::engram::source::{ENGRAM_SOURCE_COMMAND_BUDGET, EngramBasisPlace};
use crate::engram::turn_checks::batch_binds::{
    engram_launch_batch_members, engram_launch_needs_held_read,
};
use crate::engram::turn_checks::carried::{
    ENGRAM_CHECK_CREDIT_LINE_MAX_BYTES, ENGRAM_CHECK_CREDIT_LINE_PREFIX,
    ENGRAM_LAUNCH_DROP_ASSOCIATION, EngramLaunchDisposition, EngramWriterAct,
    engram_carried_check_expired, engram_carry_check, engram_check_is_launcher_full,
    engram_command_reads_only, engram_dropped_launch_line, engram_dropped_launch_may_have_run,
    engram_fence_carried_checks, engram_fence_carried_checks_for_edit,
    engram_fence_carried_for_other_session, engram_fence_carried_for_own_command,
    engram_launch_disposition, engram_launcher_words, engram_note_observed_launch_location,
    engram_note_unmatched_launch, engram_retire_changed_check,
};
use crate::engram::turn_checks::claude_interference::{
    engram_claude_start_cause, engram_interference_tick, engram_reconcile_claude_consumer,
    engram_reconcile_claude_work, engram_session_may_write_cached, session_may_write_with_cache,
};
use crate::engram::turn_checks::host::{EngramHost, EngramRecorderObservation};
use crate::engram::turn_checks::plain_writer_interference::detached_plain_writer_cause;
use crate::engram::turn_checks::reported_ends::{
    engram_carried_running_key_for_execution, engram_check_end_matches, engram_check_start_matches,
    engram_forget_running_codex_test_for_execution, engram_read_check_end, engram_record_check_end,
};
use crate::engram::turn_checks::reported_starts::{
    ReportedStartAttribution, RetainedLatePlacementInput, explicit_command_id,
};
use crate::engram::turn_checks::write_places::{
    EngramCommandPlaces, EngramLineChanges, EngramLostMove, engram_command_write_places,
    engram_line_changes, engram_line_lost_move, engram_resolve_lost_move,
};
use crate::engram::unadmitted::{
    EngramOtherRootNoticeRead, observe_runtime_unadmitted_captured_end,
    observe_runtime_unadmitted_command, observe_runtime_unadmitted_declared_end,
    observe_runtime_unadmitted_recognized_command, ordinary_runtime_observation_enabled,
    runtime_observation_check_owner, runtime_observed_command_needs_completion,
    runtime_unadmitted_trace,
};
use crate::engram::verification_record::{
    TestRunVerificationAck, engram_verification_record_registration_bound,
    engram_verification_record_unassociable_locked,
};
use crate::host_reads::capture_lifetime::CaptureLifetime;
#[cfg(test)]
use crate::host_reads::pinned_git_read::SOURCE_READ_TIMEOUT;
use crate::session::RuntimeToken;
use crate::state::{AppState, SessionRecord, StateInner};
use crate::test_run::{
    TestCommandOriginalStart, TestRunCommandOrigin,
    clear_finished_unclassified_test_commands_locked, test_run_command_execution_id,
    test_run_runtime_identity,
};
use crate::test_run::{TestRunState, plain_writer_root};
use crate::turns::stamp_now;
#[cfg(test)]
use crate::wire::DelegationWritePolicy;
use crate::wire::{Agent, Author, Message, SessionStatus};
use serde::{Deserialize, Serialize};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(test)]
thread_local! {
    // This thread's deterministic clock and optional post-resolution step.
    // Production never uses the fixture clock or bookkeeping hook.
    pub(crate) static TEST_ENGRAM_COMMAND_START_TIMING: std::cell::RefCell<Option<(String, Option<String>)>> = const {
        std::cell::RefCell::new(None)
    };
    // Optional test hook invoked in `note_engram_command_started_with_card` after
    // off-lock resolution and before the final state-lock placement write,
    // used to deterministically interleave a closing capture with start
    // processing.
    pub(crate) static TEST_ENGRAM_AFTER_START_RESOLUTION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
    // Optional test hook invoked in `note_engram_command_described_with_flush`
    // after off-lock resolution and before the final state lock, used to
    // deterministically interleave turn rollover or conflicting starts.
    pub(crate) static TEST_BEFORE_DESCRIBE_APPLY_LOCK: std::cell::RefCell<
        Option<Box<dyn FnOnce()>>,
    > = const { std::cell::RefCell::new(None) };
}

pub(crate) fn engram_command_started_at() -> String {
    #[cfg(test)]
    if let Some(now) = TEST_ENGRAM_COMMAND_START_TIMING
        .with(|slot| slot.borrow().as_ref().map(|(now, _)| now.clone()))
    {
        return now;
    }
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramVerificationKind {
    Test,
    Build,
}

impl EngramVerificationKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Build => "build",
        }
    }
}

// Bounds shared by actual command facts and explicit registered verification.
pub(crate) const ENGRAM_TURN_CHECK_LIMIT: usize = 16;
pub(crate) const ENGRAM_CHECK_SUMMARY_MAX_BYTES: usize = 4096;
pub(crate) const ENGRAM_CHECK_REF_MAX_BYTES: usize = 1024;

/// Something a check captures on its own thread, so a runtime's event reader
/// is never held up by the processes it spawns: a source snapshot
/// (`EngramBasisCapture`) or a toolchain label (`EngramToolchainCapture`).
#[derive(Debug, Default)]
pub(crate) struct EngramCapture<T> {
    /// The captured value once the capture finished; unset while it runs.
    pub(crate) result: Mutex<Option<T>>,
    /// UTC completion of this measurement, published with its result. It is
    /// never reconstructed from a command's end or a later closing turn.
    pub(crate) measured_at: Mutex<Option<String>>,
    pub(crate) ready: std::sync::Condvar,
    /// When it finished, on the interference clock
    /// (`claude_interference.rs`), set under `result`'s lock with the
    /// value, so whoever sees the value sees the instant too. It is taken
    /// from the clock alone, never under the state lock.
    pub(crate) ready_tick: std::sync::atomic::AtomicU64,
}

/// A content-revision source basis, or `None` when it could not be taken.
pub(crate) type EngramBasisCapture = EngramCapture<Option<EngramExecutionSourceBasis>>;

/// A toolchain label (`engram_toolchain_label`), or `None` when TermAl
/// cannot name the toolchain.
#[cfg(test)]
pub(crate) type EngramToolchainCapture = EngramCapture<Option<String>>;

/// At most this many capture workers of one session run at once
/// (`capture_workers`): a new check starts only while fewer run. A kept check
/// has at most three (its two snapshots and a toolchain probe), but a check
/// dropped while they run (past the check limit, invalidated, abandoned, or
/// left by its grant) keeps its workers until they finish, so without this a
/// stream of fast tests on a slow worktree could pile up snapshots without
/// bound.
pub(crate) const ENGRAM_CAPTURE_WORKER_LIMIT: usize = 2 * ENGRAM_TURN_CHECK_LIMIT;

/// The source basis at `place` (a check's target: its worktree, or exactly
/// the turn's named source root), taken on its own thread counted in
/// `workers`.
pub(crate) fn engram_spawn_basis_capture(
    place: EngramBasisPlace,
    workers: &Arc<std::sync::atomic::AtomicUsize>,
    provenance: EngramRootCapture,
    lifetime: &Arc<CaptureLifetime>,
    state: AppState,
    session: String,
) -> Arc<EngramBasisCapture> {
    #[cfg(test)]
    let worker_clock = SourceTestClock::for_worker();
    EngramCapture::spawn(workers, lifetime, move || {
        #[cfg(test)]
        let _clock = worker_clock.map(|install| install());
        provenance.stamp(
            state
                .engram_observation_source_capture(&session, &place, ENGRAM_SOURCE_COMMAND_BUDGET)
                .ok()
                .flatten(),
        )
    })
}

#[cfg(test)]
thread_local! {
    /// The toolchain label a check started on this test thread gets in place
    /// of the host's (`engram_toolchain_label`), so a test's evidence does
    /// not depend on the toolchain the machine running it has installed.
    pub(crate) static TEST_ENGRAM_TOOLCHAIN_LABEL: std::cell::RefCell<Option<Option<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// The toolchain label of the check `command` run in `directory`, taken on
/// its own thread counted in `workers`.
#[cfg(test)]
fn engram_spawn_toolchain_capture(
    command: EngramCheckCommand,
    directory: PathBuf,
    workers: &Arc<std::sync::atomic::AtomicUsize>,
    lifetime: &Arc<CaptureLifetime>,
) -> Arc<EngramToolchainCapture> {
    if let Some(label) = TEST_ENGRAM_TOOLCHAIN_LABEL.with(|label| label.borrow().clone()) {
        return EngramToolchainCapture::settled(label);
    }
    EngramCapture::spawn(workers, lifetime, move || {
        engram_toolchain_label(
            &command,
            &directory,
            std::time::Instant::now() + SOURCE_READ_TIMEOUT,
        )
    })
}

/// One running capture worker, counted in its session's `capture_workers`
/// until it is dropped: when its capture returns, or unwinds.
struct EngramCaptureWorker(Arc<std::sync::atomic::AtomicUsize>);

impl EngramCaptureWorker {
    fn start(workers: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        workers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(workers.clone())
    }
}

impl Drop for EngramCaptureWorker {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl<T: Clone + Send + 'static> EngramCapture<T> {
    /// Runs `capture` on its own thread, counted in `workers` while it runs:
    /// the count drops before the result is published, so a caller that saw
    /// the capture ready also sees it no longer counted.
    pub(crate) fn spawn(
        workers: &Arc<std::sync::atomic::AtomicUsize>,
        lifetime: &Arc<CaptureLifetime>,
        capture: impl FnOnce() -> T + Send + 'static,
    ) -> Arc<Self> {
        let pending = Arc::new(Self {
            result: Mutex::new(None),
            measured_at: Mutex::new(None),
            ready: std::sync::Condvar::new(),
            ready_tick: std::sync::atomic::AtomicU64::new(0),
        });
        let filling = pending.clone();
        let worker = EngramCaptureWorker::start(workers);
        // The source/toolchain reader owns its absolute operation deadline.
        // A second worker-age cap would shorten a later admitted source call.
        if let Err(error) = lifetime.spawn_observer("termal-check-capture", move || {
            let value = capture();
            drop(worker);
            filling.finish(value);
        }) {
            eprintln!("engram> check capture did not start: {error}");
        }
        pending
    }

    /// A capture that is already finished with `value`.
    pub(crate) fn settled(value: T) -> Arc<Self> {
        let settled = Arc::new(Self {
            result: Mutex::new(None),
            measured_at: Mutex::new(None),
            ready: std::sync::Condvar::new(),
            ready_tick: std::sync::atomic::AtomicU64::new(0),
        });
        settled.finish(value);
        settled
    }

    pub(crate) fn finish(&self, value: T) {
        let mut result = self.result.lock().expect("Engram capture mutex poisoned");
        *self
            .measured_at
            .lock()
            .expect("Engram capture time mutex poisoned") =
            Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        self.ready_tick.store(
            engram_interference_tick(),
            std::sync::atomic::Ordering::SeqCst,
        );
        *result = Some(value);
        drop(result);
        self.ready.notify_all();
    }

    /// Inspect a completed measurement without waiting for its worker or a
    /// contended publication lock. Missing metadata remains unknown.
    pub(crate) fn measured_value(&self) -> Option<(T, String)> {
        let result = self.result.try_lock().ok()?;
        Some((
            result.as_ref()?.clone(),
            self.measured_at.try_lock().ok()?.clone()?,
        ))
    }

    /// When the capture finished, on the interference clock; `None` while it
    /// runs.
    pub(crate) fn ready_tick(&self) -> Option<u64> {
        let result = self.result.lock().expect("Engram capture mutex poisoned");
        result
            .is_some()
            .then(|| self.ready_tick.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Whether the capture has finished, with or without a value.
    pub(crate) fn is_ready(&self) -> bool {
        self.result
            .lock()
            .expect("Engram capture mutex poisoned")
            .is_some()
    }

    /// The captured value, waiting for it until `deadline`; `None` when it is
    /// not ready in time.
    pub(crate) fn wait_until(&self, deadline: std::time::Instant) -> Option<T> {
        let mut result = self.result.lock().expect("Engram capture mutex poisoned");
        loop {
            if let Some(captured) = result.as_ref() {
                return Some(captured.clone());
            }
            let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
            result = self
                .ready
                .wait_timeout(result, remaining)
                .expect("Engram capture mutex poisoned")
                .0;
        }
    }
}

/// A test the agent ran during the turn `host_turn_ref` mediates, as TermAl saw it
/// start and end.
#[derive(Clone, Debug)]
pub(crate) struct EngramTurnCheck {
    pub(crate) host_turn_ref: String,
    pub(crate) key: String,
    /// The check's place in the turn, which keeps its observation ids unique
    /// even when a runtime reuses a key (Codex falls back to the command).
    pub(crate) sequence: usize,
    pub(crate) command: EngramCheckCommand,
    /// For a declared test command (`engram/declared_tests/commands.rs`): the entry it
    /// matched, the declaration's hash and the artifact's start image, kept
    /// from its start and verified again at its end. `None` for a built-in.
    pub(crate) declared: Option<Box<EngramDeclaredBinding>>,
    /// Where the command ran and which worktree it is credited to; a repeated
    /// start that says otherwise drops the check.
    pub(crate) target: EngramCheckTarget,
    /// The toolchain label, taken as the check started from the directory
    /// the command ran in, whose toolchain overrides chose what it ran with
    /// (`engram_toolchain_label`), so a toolchain file edited after the check
    /// cannot relabel it.
    #[cfg(test)]
    pub(crate) toolchain: Arc<EngramToolchainCapture>,
    pub(crate) started_at: String,
    /// The Codex sandbox mode the turn ran under, when known. Other
    /// runtimes' approval modes are not sandboxes, so they have none.
    #[cfg(test)]
    pub(crate) sandbox: Option<String>,
    pub(crate) start_basis: Arc<EngramBasisCapture>,
    /// Another command of the same agent that may write in the check's
    /// worktree (`engram_mark_own_checks_for_command`; not one that only
    /// reads or runs in another worktree), a file edit from the same agent,
    /// or another writable session in the same worktree, overlapped the check
    /// while it was open to writes (`open_to_writes`) or began before the
    /// check's interference boundary closed (`overlaps_started_at`), so its
    /// snapshots may have read content it did not test: its outcome is
    /// unknown. Set when the overlap happens, never reconstructed later.
    pub(crate) overlapped: bool,
    /// What overlapped it first, as the holder is told
    /// (`EngramTurnCheck::note_overlap`): another command of this session
    /// that started, ran there or was still running, a session that may write
    /// where it ran and why that session matched, or a write TermAl made
    /// there. `None` when nothing named it.
    pub(crate) overlap_cause: Option<String>,
    /// Why Claude work with no verified completion fenced it, stored when it
    /// was fenced (`claude/outstanding_work.rs`): the reason a successful run
    /// of it earns no credit is told as that cause, not as an overlap to run
    /// again, and a later end of that work does not erase it.
    pub(crate) fenced_by_outstanding: Option<ClaudeHazardCause>,
    /// The runtime supplied only part of the output. Diagnostic metadata,
    /// never passing evidence; the persisted file path is not retained.
    pub(crate) runtime_output_cut: bool,
    pub(crate) end: Option<EngramTurnCheckEnd>,
    /// When its command's end was recorded on the interference clock
    /// (`claude_interference.rs`). Its evidence interval closes only
    /// once its snapshots are taken as well (`interference_end`).
    pub(crate) ended_at: Option<u64>,
    /// Its runtime keyed it by its own command line, as Codex keys a command
    /// whose item has no id: such a key names no one run, so it is never
    /// carried to wait for a later end (`reported_ends.rs`).
    pub(crate) keyed_by_line: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct EngramTurnCheckEnd {
    #[cfg(test)]
    pub(crate) exit: EngramCommandExit,
    /// Build, or focused Node Test, ingress/rejection facts, never used as
    /// eligible exit references.
    #[cfg(test)]
    pub(crate) build_diagnostic: Option<EngramBuildDiagnostic>,
    /// The runner's result lines (`engram_check_result_lines`).
    #[cfg(test)]
    pub(crate) result_lines: Vec<String>,
    /// The result lines show at least one test passed
    /// (`engram_check_showed_passing_tests`); without that a check cannot
    /// claim success.
    #[cfg(test)]
    pub(crate) showed_passing_tests: bool,
    /// A focused launcher run whose records back a pass but whose summary
    /// has no `focused:` stage line (`engram_focused_stage_line_missing`).
    #[cfg(test)]
    pub(crate) focused_stage_line_missing: bool,
    /// A launcher run whose own terminal record says it ran no stage
    /// (`engram_launcher_output_ran_no_stage`): its failed exit is no test's
    /// failure, so the check ends unknown (`engram_check_end_outcome`).
    #[cfg(test)]
    pub(crate) launcher_ran_no_stage: bool,
    pub(crate) end_basis: Arc<EngramBasisCapture>,
    /// A declared check's result, judged from its artifact on its own thread
    /// as its command ended (`engram_declared_result`); it decides the
    /// outcome in place of the exit and the result lines.
    pub(crate) declared: Option<Arc<EngramCapture<EngramDeclaredResult>>>,
    /// When the check's command ended `NotFinished` and therefore remains live
    /// in `running_command_keys`, its original first-start interference tick so
    /// later frames for that same invocation do not self-mark this check while a
    /// new invocation reusing the same key still overlaps it.
    pub(crate) still_running_started_at: Option<u64>,
}

/// A declared check's result as its end captured it, or `None` for a
/// built-in check. A capture still in progress is UNKNOWN at this read.
#[cfg(test)]
pub(crate) fn engram_declared_result_of(end: &EngramTurnCheckEnd) -> Option<EngramDeclaredResult> {
    end.declared.as_ref().map(|capture| {
        capture
            .wait_until(std::time::Instant::now())
            .unwrap_or_else(|| EngramDeclaredResult {
                format: EngramDeclaredArtifactFormat::Trx,
                verdict: EngramTrxVerdict::Unknown("the artifact was not read in time".to_owned()),
                artifact: None,
                outcome: None,
                counters: None,
            })
    })
}

/// Why a declared check ended UNKNOWN, or `None` for a built-in check or a
/// declared one that passed or failed.
#[cfg(test)]
pub(crate) fn engram_declared_unknown_reason(end: &EngramTurnCheckEnd) -> Option<String> {
    match engram_declared_result_of(end).map(|result| result.verdict) {
        Some(EngramTrxVerdict::Unknown(reason)) => Some(reason),
        _ => None,
    }
}

/// A bounded identity for another command, without exposing its raw tool key.
pub(crate) fn engram_session_command_label(key: &str) -> String {
    format!(
        "another command of this session (key {})",
        &sha256_hex(key.as_bytes())[..12]
    )
}

/// Marks as overlapped every check of `record` whose evidence interval may have
/// overlapped the session's command `key` (`overlaps_started_at`: still open to
/// writes, or closed no earlier than `command_started_at`): a command that only
/// reads writes nowhere, and one placed in other worktrees cannot reach an
/// ordinary check's root (`engram_worktrees_may_hold`, as for another
/// session's command). A declared check is judged from a Git-ignored
/// artifact no snapshot sees, which a command placed elsewhere may still
/// write by path, so any command that may write marks it. With
/// `running_own`, only the check that this same running invocation itself runs
/// is left alone (including after `NotFinished` via matching
/// `still_running_started_at`): a command does not overlap its own check, while
/// a new invocation reusing the key still marks an earlier overlapping check.
/// `did` says what the command did, as its cause tells it.
/// Conservatively records a shell directory move reported by a refused or
/// conflicted command frame without overwriting an existing pending move of
/// `key`. If the refused frame changes directory, the shell's location becomes
/// uncertain among its current directory, any existing pending destination, and
/// the refused frame's own destination(s).
fn engram_note_refused_shell_move(
    record: &mut SessionRecord,
    runtime: &Option<RuntimeToken>,
    shell_move: EngramShellMove,
    moving_to: Option<String>,
    loss: Option<EngramLostMove>,
) {
    if shell_move == EngramShellMove::Stays || record.runtime.runtime_token() != *runtime {
        return;
    }
    let shell = EngramShellDirectory::current(record);
    match (shell_move, loss) {
        (_, Some(loss)) => shell.lose(loss.targets, loss.computed),
        (EngramShellMove::To(_), None) => {
            let unresolved = moving_to.is_none();
            shell.lose(moving_to.into_iter().collect(), unresolved);
        }
        _ => shell.lose(Vec::new(), true),
    }
}

fn engram_mark_own_checks_for_command(
    record: &mut SessionRecord,
    key: &str,
    worktrees: &[Option<String>],
    reads_only: bool,
    running_own: bool,
    command_started_at: Option<u64>,
    did: &str,
) {
    if reads_only {
        return;
    }
    for check in &mut record.engram.active_turn_checks {
        let same_running_invocation = match &check.end {
            None => true,
            Some(end) => end
                .still_running_started_at
                .zip(command_started_at)
                .is_some_and(|(own, current)| own == current),
        };
        if running_own && check.key == key && same_running_invocation {
            continue;
        }
        if check.overlaps_started_at(command_started_at)
            && (check.declared.is_some()
                || engram_worktrees_may_hold(worktrees, &engram_path_key(&check.target.root)))
        {
            check.note_overlap(|| format!("{} {did}", engram_session_command_label(key)));
        }
    }
}

/// Whether the session's running command `key` may write under a check in
/// the worktree with key `root`, by the places kept for it
/// (`engram_note_command_worktrees`: none for one that only reads, at least
/// one otherwise). A command whose places were not kept may write anywhere.
/// For a `declared` check, whose artifact a command placed elsewhere may
/// write by path, any command that may write at all may write under it.
fn engram_running_command_may_write_in(
    record: &SessionRecord,
    key: &str,
    root: &str,
    declared: bool,
) -> bool {
    if record.engram.evicted_running_command_keys.contains(key) {
        return true;
    }
    record
        .engram
        .running_command_worktrees
        .iter()
        .find(|(running, _)| running == key)
        .is_none_or(|(_, worktrees)| {
            if declared {
                !worktrees.is_empty()
            } else {
                engram_worktrees_may_hold(worktrees, root)
            }
        })
}

/// What overlapped a check, as the parenthesis its holder's line ends its
/// reason with, or nothing when nothing named it.
pub(crate) fn engram_overlap_cause_suffix(cause: Option<&str>) -> String {
    cause.map_or_else(String::new, |cause| format!(" ({cause})"))
}

/// Identifies an unrecorded check without copying command arguments or a
/// runtime key, either of which may contain a secret.
pub(crate) fn engram_unrecorded_check_line(command: &EngramCheckCommand, cause: &str) -> String {
    format!(
        "{ENGRAM_CHECK_CREDIT_LINE_PREFIX} a {} {} (check {}) was not recorded: {cause}.",
        command.program,
        command.kind.label(),
        engram_check_fingerprint(command)
    )
}

/// A check closed with outcome Unknown because no end was reported for it by
/// a turn boundary (`engram_close_unended_checks`), kept by its runtime key so
/// the first end reported later under that key, with no check running under
/// it, is told to the holder once as an observation (`engram_late_end_line`),
/// never as a second outcome. Retired by that end, or by a new check starting
/// under the key, whose ends are its own; a start that starts no check keeps
/// it.
#[derive(Clone, Debug)]
pub(crate) struct EngramUnendedClosure {
    pub(crate) key: String,
    pub(crate) command: EngramCheckCommand,
}

/// At most this many closures are kept for late ends, newest last.
const ENGRAM_UNENDED_CLOSURE_LIMIT: usize = ENGRAM_TURN_CHECK_LIMIT;

/// Closes, with outcome Unknown, each live check of `host_turn_ref` (of any grant
/// when `None`) whose start the host saw but whose end was never reported
/// (a runtime that lost the command's completion), as `boundary` drops the
/// live checks, and returns the holder lines that say so. A completed
/// launch-only check or a carried full gate is absent from this collection.
/// A focused launcher's explicit NotFinished reply leaves its check open;
/// without verified correlation it receives the same honest Unknown closure
/// and registered-run advice. Each closure is kept for a late end
/// (`engram_late_end_line`). Runs only at a turn boundary: no timer.
pub(crate) fn engram_close_unended_checks(
    engram: &mut EngramSessionState,
    host_turn_ref: Option<&str>,
    boundary: &str,
) -> Vec<String> {
    let mut lines = Vec::new();
    for check in &engram.active_turn_checks {
        if check.end.is_some() || host_turn_ref.is_some_and(|grant| grant != check.host_turn_ref) {
            continue;
        }
        lines.push(engram_unrecorded_check_line(
            &check.command,
            &format!(
                "no end was reported for it by {boundary}, so it was closed with outcome \
                 Unknown and is not credited; {}",
                engram_registered_run_advice(&check.command).unwrap_or("run it again to record it")
            ),
        ));
        engram
            .unended_check_closures
            .retain(|closed| closed.key != check.key);
        engram
            .unended_check_closures
            .push_back(EngramUnendedClosure {
                key: check.key.clone(),
                command: check.command.clone(),
            });
        while engram.unended_check_closures.len() > ENGRAM_UNENDED_CLOSURE_LIMIT {
            engram.unended_check_closures.pop_front();
        }
    }
    lines
}

/// The holder line for an end reported, with no check running under its key,
/// under the key of a check closed with outcome Unknown. It states what was
/// observed, the end's exit status and the command it was reported for, and
/// claims no identity: a runtime may reuse a key, and an end may name its
/// command by a title only, so the end need not be the closed check's. It is
/// not a second outcome. Like `engram_unrecorded_check_line`, it copies no
/// command arguments or runtime key: the ended command is named by its check
/// label when it is a recognised check, and otherwise by a fingerprint of its
/// text.
pub(crate) fn engram_late_end_line(
    closed: &EngramCheckCommand,
    ended: &str,
    exit: Option<EngramCommandExit>,
) -> String {
    let status = match exit {
        Some(EngramCommandExit::Code(code)) => format!("exit code {code}"),
        Some(EngramCommandExit::ReportedSuccess) => {
            "success reported without an exit code".to_owned()
        }
        Some(EngramCommandExit::NotFinished) => "moved to the background".to_owned(),
        Some(EngramCommandExit::Unknown) | None => "no exit status".to_owned(),
    };
    let ended = match engram_check_command_like(ended, closed) {
        Some(command) => engram_check_label(&command),
        None => format!(
            "a command (text fingerprint {})",
            &sha256_hex(ended.as_bytes())[..ENGRAM_LATE_END_TEXT_FINGERPRINT_LEN]
        ),
    };
    format!(
        "{ENGRAM_CHECK_CREDIT_LINE_PREFIX} an end ({status}) was reported for {ended} under the \
         same runtime id after {} was closed with outcome Unknown; it is not recorded; {}.",
        engram_check_label(closed),
        engram_registered_run_advice(closed).unwrap_or("run the check again to record it")
    )
}

/// A missing provider end cannot establish whether an independently
/// registered launcher run is still alive or already terminal.
pub(crate) fn engram_registered_run_advice(command: &EngramCheckCommand) -> Option<&'static str> {
    engram_launcher_words(command).is_some().then_some(
        "check registered launcher runs for this root and input before starting another run; \
         rerun only if none covers the intended check",
    )
}

/// How many hex digits of an ended command's text fingerprint a late-end
/// line shows: enough to tell commands apart, not to stand in for the text.
const ENGRAM_LATE_END_TEXT_FINGERPRINT_LEN: usize = 12;

/// A check named as a holder line names it: program, kind and fingerprint,
/// with no command arguments.
fn engram_check_label(command: &EngramCheckCommand) -> String {
    format!(
        "a {} {} (check {})",
        command.program,
        command.kind.label(),
        engram_check_fingerprint(command)
    )
}

/// Publish only after the caller accepts this notice for the live owner.
/// The bounded prompt line can discard older notices; its host-log fallback
/// must retain each complete redacted identity and cause before that merge.
pub(crate) fn engram_publish_check_notice(
    session_id: &str,
    engram: &mut EngramSessionState,
    line: String,
    log: &mut impl std::io::Write,
) {
    let _ = writeln!(log, "engram> session={session_id} {line}");
    // A first credit line bypasses merge truncation. Retain the complete
    // diagnostic above, but apply the same prompt budget before publication.
    let line = if line.starts_with(ENGRAM_CHECK_CREDIT_LINE_PREFIX)
        && line.len() > ENGRAM_CHECK_CREDIT_LINE_MAX_BYTES
    {
        let suffix = " ... (remaining details in the host log)";
        let mut end = ENGRAM_CHECK_CREDIT_LINE_MAX_BYTES.saturating_sub(suffix.len());
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}{suffix}", &line[..end])
    } else {
        line
    };
    engram.set_pending_source_root_line(line);
}

/// Whether the session at `index` may write: a read-only delegation child
/// cannot. Uncached reference predicate kept for parity and unit tests;
/// production paths use `engram_session_may_write_cached`.
#[cfg(test)]
pub(crate) fn engram_session_may_write(inner: &StateInner, index: usize) -> bool {
    let session_id = &inner.sessions[index].session.id;
    !inner.delegations.iter().any(|delegation| {
        &delegation.child_session_id == session_id
            && matches!(delegation.write_policy, DelegationWritePolicy::ReadOnly)
    })
}

/// At most this many running commands of one session keep the worktrees
/// they may write in (`running_command_worktrees`); past it the oldest is
/// forgotten. A command whose end its runtime never reports would otherwise
/// be kept until the session's next turn.
pub(crate) const ENGRAM_RUNNING_COMMAND_LIMIT: usize = 64;

/// The worktrees a command may write in, `None` for one TermAl cannot name
/// (which its caller then reads as where the session works,
/// `engram_place_command_worktrees`, rather than as every worktree):
/// that of each place it may run in (`EngramCommandPlaces`, from
/// `engram_command_write_places`), anywhere as well when those may be
/// anywhere, and that of each place its own directory changes may lead to
/// from there, those in the script a shell wrapper runs
/// (`bash -lc 'cd x && …'`) included: a `cd` TermAl follows
/// (`engram_shell_move`), or each absolute literal target of a line it cannot
/// follow (`engram_line_changes`, `engram_resolve_lost_move`), with anywhere
/// for any other change of such a line and for a target that does not
/// resolve. A relative change of a lost shell may start from a place TermAl
/// knows only as resolved, not as the shell spells it (a link's `..`), so it
/// may lead anywhere too. A PowerShell wrapper that starts its script
/// elsewhere (`-WorkingDirectory`) may write in any. A command that writes
/// elsewhere by path (`git -C`, a redirection) is not seen. `ran_lost` is
/// `ran`'s own changes already resolved for the shell TermAl loses to it
/// (`engram_line_lost_move`), reused rather than resolved again when TermAl
/// cannot follow `ran`: such a line keeps only absolute targets, which lead
/// where they do from any place. Resolves on the file system, so never under
/// the state lock.
pub(crate) fn engram_command_worktrees(
    workdir: &str,
    places: &EngramCommandPlaces,
    ran: Option<&str>,
    ran_lost: Option<&EngramLostMove>,
) -> Vec<Option<String>> {
    let starts = places
        .directories
        .iter()
        .map(|directory| match directory {
            Some(directory) => FsPath::new(workdir).join(directory),
            None => PathBuf::from(workdir),
        })
        .collect::<Vec<_>>();
    let mut worktrees = starts
        .iter()
        .map(|place| Some(engram_worktree_root(place)))
        .collect::<Vec<_>>();
    if places.anywhere {
        worktrees.push(None);
    }
    if let Some(ran) = ran {
        // The shell move below covers pushd's directory. Independently track
        // the worker launched from the script, even for detached plain input.
        // Keep uncertain placement as well as any plausible worker roots.
        // None alone covers only where the writer's own session works.
        let worker = engram_one_call_prefix(ran.trim()).map_or(ran, |(_, line)| line);
        let absolute = engram_check_command(worker)
            .or_else(|| engram_detached_focused_writer(worker))
            .filter(engram_has_absolute_launcher_script);
        if let Some(script_root) = absolute
            .as_ref()
            .and_then(engram_absolute_launcher_script_root)
        {
            worktrees.push(Some(engram_worktree_root(&script_root)));
        } else {
            let scripts = engram_possible_absolute_launchers(worker);
            if absolute.is_some() || !scripts.is_empty() {
                worktrees.push(None);
                for script in scripts {
                    if let Some(root) = engram_launcher_writer_worktree(FsPath::new(&script)) {
                        worktrees.push(Some(engram_path_key(&root)));
                    }
                }
            }
        }
        let (script, _) = engram_unwrap_shell_command(ran);
        let lines = if script == ran {
            vec![ran]
        } else {
            vec![ran, script.as_str()]
        };
        let bases = if places.shell_lost {
            vec![None]
        } else {
            starts
                .iter()
                .map(|place| Some(place.to_string_lossy().into_owned()))
                .collect::<Vec<_>>()
        };
        for (index, line) in lines.into_iter().enumerate() {
            // A PowerShell wrapper told to start elsewhere may write there.
            if engram_wrapper_sets_directory(line) {
                worktrees.push(None);
            }
            let moved = match (engram_shell_move(line), ran_lost.filter(|_| index == 0)) {
                (EngramShellMove::Stays, _) => continue,
                (EngramShellMove::Lost, Some(lost)) => lost.clone(),
                (EngramShellMove::Lost, None) => {
                    engram_resolve_lost_move(&bases, &engram_line_changes(line))
                }
                (EngramShellMove::To(to), _) => engram_resolve_lost_move(
                    &bases,
                    &EngramLineChanges {
                        targets: vec![to],
                        hidden: false,
                    },
                ),
            };
            worktrees.extend(
                moved
                    .targets
                    .iter()
                    .map(|target| Some(engram_worktree_root(FsPath::new(target)))),
            );
            if moved.computed {
                worktrees.push(None);
            }
        }
    }
    worktrees.sort();
    worktrees.dedup();
    worktrees
}

/// The key of the named source root the turn of `record` works in, while
/// it holds a grant. The record keeps the root after the turn ends, until the
/// next grant begins, so it counts only while a grant is held: a later turn
/// that begins none does not work there.
pub(crate) fn engram_turn_named_root_key(record: &SessionRecord) -> Option<String> {
    record
        .engram
        .observed_source_root()
        .filter(|_| runtime_observation_check_owner(record).is_some())
        .map(|turn_root| engram_path_key(FsPath::new(&turn_root.root)))
}

/// `worktrees`, where a command of `record` may write
/// (`engram_command_worktrees`), with a place TermAl cannot name read as
/// where its session works rather than as every worktree on the host: its
/// workdir's worktree, as last resolved, and its turn's named source root,
/// beside the places the command is known to be among (a lost shell's).
/// Also whether there was such a place. A session whose own workdir was
/// never resolved still counts anywhere (`None`): nothing says where it
/// works. The narrowing applies to other sessions' checks and ordinary
/// checks; `engram_fence_carried_for_own_command` reads the returned
/// `unplaced` flag so a holder's own unplaced writing command still fences
/// every open carried check of the holder, as a path-less edit already does.
///
/// What this leaves unseen: a session that went into another session's
/// worktree by a `cd` TermAl could not follow, and wrote there only
/// transiently or only in a directory Git ignores. A write that stays is
/// caught by the before/after complete `source_id` snapshots of the check it
/// landed under.
/// The wider reading, that such a command may have run in every worktree,
/// marked every check on the host for as long as one session had a command
/// running from a shell TermAl had lost (a Claude background call counts as
/// running for the rest of its turn), so no check earned credit while
/// several sessions worked.
fn engram_place_command_worktrees(
    record: &SessionRecord,
    worktrees: Vec<Option<String>>,
) -> (Vec<Option<String>>, bool) {
    if !worktrees.iter().any(Option::is_none) {
        return (worktrees, false);
    }
    let mut placed: Vec<Option<String>> = worktrees.into_iter().filter(Option::is_some).collect();
    placed.push(engram_session_worktree(record));
    placed.extend(engram_turn_named_root_key(record).map(Some));
    placed.sort();
    placed.dedup();
    (placed, true)
}

/// Whether the command line `ran` of `record` only reads: a Claude
/// session's line, which its Bash tool runs, read as Bash
/// (`engram_command_reads_only`). Another runtime's line may run under a
/// shell whose reading differs, and a command whose line TermAl was not told
/// cannot be read at all, so neither does.
pub(crate) fn engram_session_command_reads_only(record: &SessionRecord, ran: Option<&str>) -> bool {
    record.session.agent == Agent::Claude
        && ran.is_some_and(|ran| engram_command_reads_only(ran, &record.session.workdir))
}

/// Snapshot of an open live command continuation captured before off-lock
/// placement resolution so later locks can confirm the same open entry,
/// key owner, attached runtime token, and turn generation before merging
/// retained-placement worktrees.
struct LiveContinuationTarget {
    attribution: ReportedStartAttribution,
    attached_runtime: Option<RuntimeToken>,
    turn_generation: u64,
    expected_execution_id: Option<String>,
    was_worktree_evicted: bool,
}

fn live_partial_continuation_frame(ran: Option<&str>, cwd: Option<&str>) -> bool {
    let has_ran = ran.is_some_and(|cmd| !cmd.trim().is_empty());
    let has_cwd = cwd.is_some_and(|dir| !dir.trim().is_empty());
    has_ran != has_cwd
}

fn capture_live_continuation_target(
    inner: &StateInner,
    index: usize,
    session_id: &str,
    key: &str,
    attribution: Option<&ReportedStartAttribution>,
    require_acp_command_match: Option<Option<&str>>,
) -> Option<LiveContinuationTarget> {
    if key.trim().is_empty() {
        return None;
    }
    let record = &inner.sessions[index];
    let still_live_in_worktrees = record
        .engram
        .running_command_worktrees
        .iter()
        .any(|(running, _)| running == key);
    let still_live_in_collections =
        still_live_in_worktrees || record.engram.running_command_keys.contains_key(key);
    if !still_live_in_collections && require_acp_command_match.is_none() {
        return None;
    }
    let attribution = attribution?;
    let attached_runtime = record.runtime.runtime_token();
    if !attached_runtime
        .as_ref()
        .is_none_or(|attached| attribution.runtime.as_ref() == Some(attached))
    {
        return None;
    }
    if let Some(progress_ran) = require_acp_command_match {
        if attribution.provider.acp_runtime().is_none() {
            return None;
        }
        let (expected_execution_id, was_worktree_evicted) = inner
            .engram_reported_command_starts
            .open_acp_progress_continuation_identity(
                session_id,
                attribution.provider,
                attribution.runtime.as_ref(),
                key,
                attribution.turn_generation,
                attribution.completion_turn_generation,
                still_live_in_worktrees,
                progress_ran,
            )?;
        return Some(LiveContinuationTarget {
            attribution: attribution.clone(),
            attached_runtime,
            turn_generation: record.active_turn_generation,
            expected_execution_id,
            was_worktree_evicted,
        });
    }
    inner
        .engram_reported_command_starts
        .has_open_continuation_start(
            session_id,
            attribution.provider,
            attribution.runtime.as_ref(),
            key,
            attribution.turn_generation,
            attribution.completion_turn_generation,
            still_live_in_worktrees,
        )
        .then(|| LiveContinuationTarget {
            attribution: attribution.clone(),
            attached_runtime,
            turn_generation: record.active_turn_generation,
            expected_execution_id: None,
            was_worktree_evicted: !still_live_in_worktrees,
        })
}

#[allow(clippy::too_many_arguments)]
fn confirm_live_continuation_target(
    inner: &StateInner,
    index: usize,
    session_id: &str,
    key: &str,
    target: &LiveContinuationTarget,
    current_attribution: Option<&ReportedStartAttribution>,
    still_live_in_worktrees: bool,
    require_acp_command_match: Option<Option<&str>>,
) -> bool {
    let record = &inner.sessions[index];
    let current_runtime = record.runtime.runtime_token();
    if current_runtime != target.attached_runtime
        || record.active_turn_generation != target.turn_generation
        || current_attribution != Some(&target.attribution)
        || !current_runtime
            .as_ref()
            .is_none_or(|attached| target.attribution.runtime.as_ref() == Some(attached))
    {
        return false;
    }
    if let Some(progress_ran) = require_acp_command_match {
        target.attribution.provider.acp_runtime().is_some()
            && inner
                .engram_reported_command_starts
                .open_acp_progress_continuation_identity(
                    session_id,
                    target.attribution.provider,
                    target.attribution.runtime.as_ref(),
                    key,
                    target.attribution.turn_generation,
                    target.attribution.completion_turn_generation,
                    still_live_in_worktrees,
                    progress_ran,
                )
                .is_some_and(|(execution_id, was_worktree_evicted)| {
                    execution_id == target.expected_execution_id
                        && was_worktree_evicted == target.was_worktree_evicted
                })
    } else {
        (!still_live_in_worktrees) == target.was_worktree_evicted
            && inner
                .engram_reported_command_starts
                .has_open_continuation_start(
                    session_id,
                    target.attribution.provider,
                    target.attribution.runtime.as_ref(),
                    key,
                    target.attribution.turn_generation,
                    target.attribution.completion_turn_generation,
                    still_live_in_worktrees,
                )
    }
}

/// Applies the shared `WorktreeEvicted` -> `LiveOwner` overflow-wildcard rule
/// after `engram_place_command_worktrees`: preserves the concrete placed roots
/// for coverage accounting (never recording `None` as concrete coverage) and
/// appends one wildcard `None` when a writing command lost retained places past
/// the retention cap or already carried a live overflow wildcard.
fn apply_retention_overflow_wildcard(
    worktrees: &mut Vec<Option<String>>,
    reads_only: bool,
    reinstatement_overflowed: bool,
    existing_live_overflow_wildcard: bool,
) -> (Vec<Option<String>>, bool) {
    let retention_overflow_wildcard =
        (reinstatement_overflowed || existing_live_overflow_wildcard) && !reads_only;
    let concrete_worktrees_for_coverage = worktrees.clone();
    if retention_overflow_wildcard && !worktrees.contains(&None) {
        worktrees.push(None);
    }
    (concrete_worktrees_for_coverage, retention_overflow_wildcard)
}

fn resolve_late_retained_worktrees(input: RetainedLatePlacementInput) -> Vec<Option<String>> {
    let mut resolved = input.known_worktrees;
    if let Some(places) = input.places.as_ref() {
        for cmd in &input.commands {
            for wt in engram_command_worktrees(&input.workdir, places, cmd.as_deref(), None) {
                if !resolved.contains(&wt) {
                    resolved.push(wt);
                }
            }
        }
    }
    if input.overflowed && !resolved.contains(&None) {
        resolved.push(None);
    }
    resolved
}

fn merge_worktrees_dedup(dst: &mut Vec<Option<String>>, extra: Vec<Option<String>>) {
    for worktree in extra {
        if !dst.contains(&worktree) {
            dst.push(worktree);
        }
    }
}

/// Records in `record` that its running command `key` may write in
/// `worktrees`, joining them with any recorded for it already: a later report
/// of where it runs does not undo what it may have written where it ran
/// before. Returns the command's first-start interference tick: freshly
/// recorded from `first_start_tick` when `Some(tick)`, and preserved without
/// advancing on repeated starts or later descriptions (`None` if the original
/// boundary is unknown).
fn engram_note_command_worktrees(
    record: &mut SessionRecord,
    key: &str,
    worktrees: Vec<Option<String>>,
    first_start_tick: Option<u64>,
) -> (Option<u64>, Option<String>) {
    let mut evicted_key = None;
    let running = &mut record.engram.running_command_worktrees;
    match running.iter_mut().find(|(running, _)| running == key) {
        Some((_, known)) => {
            for worktree in worktrees {
                if !known.contains(&worktree) {
                    known.push(worktree);
                }
            }
        }
        None => {
            if running.len() >= ENGRAM_RUNNING_COMMAND_LIMIT {
                let (evicted, _) = running.remove(0);
                evicted_key = Some(evicted.clone());
                if record.engram.running_command_keys.contains_key(&evicted) {
                    record.engram.evicted_running_command_keys.insert(evicted);
                } else {
                    record.engram.running_command_started_at.remove(&evicted);
                }
            }
            running.push((key.to_owned(), worktrees));
        }
    }
    let tick = if let Some(tick) = first_start_tick {
        record.engram.evicted_running_command_keys.remove(key);
        record
            .engram
            .running_command_started_at
            .insert(key.to_owned(), tick);
        Some(tick)
    } else {
        record.engram.running_command_started_at.get(key).copied()
    };
    (tick, evicted_key)
}

/// The session at `index` starts a turn: the commands of its earlier turn are
/// over (a background one it launched then is no longer followed), except
/// Claude work still outstanding (`claude/outstanding_work.rs`), which may go
/// on writing where it was placed; and it may now write under a check another
/// session of its worktree has open.
pub(crate) fn engram_note_turn_started(inner: &mut StateInner, index: usize) {
    let session_id = inner.sessions[index].session.id.clone();
    let turn_generation = inner.sessions[index].active_turn_generation;
    clear_finished_unclassified_test_commands_locked(inner, &session_id, turn_generation, false);
    let record = &mut inner.sessions[index];
    let outstanding = &record.claude_outstanding;
    inner
        .engram_reported_command_starts
        .note_turn_started(&session_id, |id| outstanding.holds(id));
    record
        .engram
        .running_command_worktrees
        .retain(|(key, _)| outstanding.holds(key));
    record
        .engram
        .running_command_started_at
        .retain(|key, _| outstanding.holds(key));
    // Every running command known now belongs to an earlier turn: this one
    // has sent none yet. Its start forgets them, as a turn's start always
    // did. Work that may outlive its turn keeps its own owner and end:
    // outstanding Claude work, carried checks and running Codex tests.
    record.engram.running_command_keys.clear();
    record.engram.evicted_running_command_keys.clear();
    record.engram.withheld_command_keys.clear();
    record.engram.uncredited_command_notice_keys.clear();
    record.engram.active_uncredited_notice_lines.clear();
    record.engram.completed_uncredited_notice_lines.clear();
    record.engram.pending_detached_launcher_notices.clear();
    engram_mark_checks_overlapped_by(inner, index, EngramWriterAct::Presence);
}

/// Publishes or updates uncredited/detached focused-launcher feedback for `key`,
/// retaining notice state until command completion so foreground-to-detached
/// transitions and later `cwd` or command updates replace stale wording cleanly
/// while preserving valid foreground notices on `cwd`-only frames and keeping
/// unchanged duplicates suppressed.
fn engram_apply_uncredited_command_notice(
    engram: &mut EngramSessionState,
    key: &str,
    ran: Option<&str>,
    dialect: EngramShellDialect,
    cwd_supplied_now: bool,
    argument_refusal: Option<String>,
    unsupported_focused: Option<(String, bool)>,
) {
    let is_detached_notice =
        argument_refusal.is_none() && matches!(unsupported_focused, Some((_, true)));
    if let Some((saved_cmd, prior_notice, ever_detached)) =
        engram.pending_detached_launcher_notices.remove(key)
    {
        if !ever_detached {
            // Prior notice was non-detached (foreground launcher or refusal).
            // Preserve existing non-detached behavior unless the invocation
            // transitions into a detached launcher form.
            if is_detached_notice && let Some((new_notice, true)) = unsupported_focused {
                engram.replace_pending_uncredited_command_line(
                    key,
                    prior_notice.as_deref(),
                    Some(new_notice.clone()),
                );
                let next_saved_cmd = ran.map(|ran| (ran.to_owned(), dialect));
                engram
                    .pending_detached_launcher_notices
                    .insert(key.to_owned(), (next_saved_cmd, Some(new_notice), true));
            } else {
                engram
                    .pending_detached_launcher_notices
                    .insert(key.to_owned(), (saved_cmd, prior_notice, false));
            }
            return;
        }
        // A cwd-only update while the invocation currently holds a non-detached
        // foreground notice (or an ordinary retraction) has no detached command
        // to reclassify; preserve its current notice unchanged.
        if ran.is_none() && saved_cmd.is_none() {
            engram
                .pending_detached_launcher_notices
                .insert(key.to_owned(), (None, prior_notice, true));
            return;
        }
        if cwd_supplied_now || ran.is_some() {
            let updated = argument_refusal
                .as_ref()
                .cloned()
                .or_else(|| unsupported_focused.as_ref().map(|(line, _)| line.clone()));
            engram.replace_pending_uncredited_command_line(
                key,
                prior_notice.as_deref(),
                updated.clone(),
            );
            let next_saved_cmd = if is_detached_notice {
                ran.map(|ran| (ran.to_owned(), dialect)).or(saved_cmd)
            } else {
                None
            };
            engram
                .pending_detached_launcher_notices
                .insert(key.to_owned(), (next_saved_cmd, updated, true));
        } else {
            engram
                .pending_detached_launcher_notices
                .insert(key.to_owned(), (saved_cmd, prior_notice, true));
        }
        return;
    }
    let published_now = !engram.uncredited_command_notice_keys.contains(key);
    let notice =
        argument_refusal.or_else(|| unsupported_focused.as_ref().map(|(line, _)| line.clone()));
    engram.set_pending_uncredited_command_line(key, notice.clone());
    if published_now && let Some(notice_line) = notice {
        let saved_cmd = is_detached_notice
            .then(|| ran.map(|ran| (ran.to_owned(), dialect)))
            .flatten();
        engram.pending_detached_launcher_notices.insert(
            key.to_owned(),
            (saved_cmd, Some(notice_line), is_detached_notice),
        );
    }
}

/// The key of the worktree the session in `record` works in, as last resolved
/// for its current workdir (`workdir_worktree`), however long ago, without
/// touching the file system: overlap marking runs under the state lock, where
/// resolving a path on a slow or unreachable volume would stall every other
/// session. `None` when it was never resolved for this workdir; such a
/// worktree is taken to be the one a check ran in, which can only make the
/// check unknown.
pub(crate) fn engram_session_worktree(record: &SessionRecord) -> Option<String> {
    record
        .engram
        .workdir_worktree
        .as_ref()
        .filter(|(workdir, _)| *workdir == record.session.workdir)
        .map(|(_, key)| key.clone())
}

/// Keeps on `record` the key of the worktree `workdir` lies in, resolved off
/// the lock (`engram_worktree_root`), while that is still its workdir.
fn engram_note_session_worktree(record: &mut SessionRecord, workdir: &str, key: String) {
    if record.session.workdir == workdir {
        record.engram.workdir_worktree = Some((workdir.to_owned(), key));
    }
}

/// The worktrees the session at `index` may write in, `None` for one TermAl
/// could not name: its workdir's, as last resolved (`engram_session_worktree`),
/// and those of its running commands (`running_command_worktrees`), which may
/// run elsewhere: in a directory their runtime reports, or where their shell
/// was moved.
pub(crate) fn engram_writer_worktrees(inner: &StateInner, index: usize) -> Vec<Option<String>> {
    let record = &inner.sessions[index];
    std::iter::once(engram_session_worktree(record))
        // A session whose turn works in its claim's named source root writes
        // there too; the root is added to, not put in place of, its workdir's.
        // The record keeps the root after the turn ends, until the next grant
        // begins, so it counts only while a grant is held: a later turn that
        // begins none does not work there.
        .chain(engram_turn_named_root_key(record).map(Some))
        .chain(
            record
                .engram
                .running_command_worktrees
                .iter()
                .flat_map(|(_, worktrees)| worktrees.iter().cloned()),
        )
        .collect()
}

/// Whether `worktrees` may hold the worktree with key `root`: one of them is
/// it, or one is a worktree TermAl could not name.
pub(crate) fn engram_worktrees_may_hold(worktrees: &[Option<String>], root: &str) -> bool {
    worktrees
        .iter()
        .any(|worktree| worktree.as_deref().is_none_or(|worktree| worktree == root))
}

fn engram_other_writer_candidate_cause(record: &SessionRecord, root: &str) -> Option<String> {
    let current = record.runtime.runtime_token();
    if let Some(running) = record
        .engram
        .running_codex_tests
        .iter()
        .find(|running| Some(&running.runtime) == current.as_ref() && running.root_key == root)
    {
        return Some(format!(
            "another session's still-running test (session {}, key {}) runs in this worktree",
            record.session.id,
            &sha256_hex(running.key.as_bytes())[..12],
        ));
    }
    engram_session_in_turn(record)
        .then(|| engram_writer_match_record(record, root))
        .flatten()
}

/// Whether another session that may write is in a turn now (running,
/// awaiting approval or stopping) in the worktree with exact key `root`, where a
/// check of the session at `index` runs, or runs a command there wherever it
/// works (`engram_writer_worktrees`): its writes could land under the check
/// without the check's agent making them. Whatever such a session does later
/// while the check is open marks the check itself
/// (`engram_mark_checks_overlapped_by`). Runs under the state lock, on
/// worktrees resolved before (`engram_unresolved_writers`); one not resolved
/// yet counts as the same. Names the first such session and why it matched
/// (`engram_writer_match`), for the line its holder is told. A Codex test
/// still running after another session's turn closed also counts, under
/// that session's current runtime, until its reported end or runtime exit.
pub(crate) fn engram_other_writer_cause_cached(
    inner: &mut StateInner,
    index: usize,
    root: &str,
) -> Option<String> {
    if let Some(cause) = detached_plain_writer_cause(inner, index, root) {
        return Some(cause);
    }
    let root = engram_path_key(FsPath::new(root));
    let StateInner {
        sessions,
        delegations,
        engram_hazard_index,
        ..
    } = inner;
    let (session_index, read_only_cache) = engram_hazard_index.split_refresh_sessions(sessions);
    for &other in &session_index.active_writer_sessions {
        if other == index {
            continue;
        }
        let Some(cause) = engram_other_writer_candidate_cause(&sessions[other], &root) else {
            continue;
        };
        if session_may_write_with_cache(read_only_cache, sessions, delegations, other) {
            return Some(cause);
        }
    }
    None
}

/// Uncached reference version of `engram_other_writer_cause_cached` kept for
/// existing read-only test callers and parity assertions.
#[cfg(test)]
pub(crate) fn engram_other_writer_cause(
    inner: &StateInner,
    index: usize,
    root: &str,
) -> Option<String> {
    if let Some(cause) = detached_plain_writer_cause(inner, index, root) {
        return Some(cause);
    }
    let root = engram_path_key(FsPath::new(root));
    inner
        .sessions
        .iter()
        .enumerate()
        .find_map(|(other, record)| {
            if other == index {
                return None;
            }
            let cause = engram_other_writer_candidate_cause(record, &root)?;
            engram_session_may_write(inner, other).then_some(cause)
        })
}

/// Whether the session is running, awaiting approval, or stopping a turn.
/// A named-root continuation waiting for its first provider enqueue is provisional.
pub(super) fn engram_session_in_turn(record: &SessionRecord) -> bool {
    !record.named_root_continuation_pending_provider()
        && matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        )
}

/// Why the session in `record` may write in the worktree with key `root`,
/// naming it, or `None` when it may not: the same places
/// `engram_writer_worktrees` holds, as `engram_worktrees_may_hold` reads
/// them, each told as the reason it matched.
fn engram_writer_match_record(record: &SessionRecord, root: &str) -> Option<String> {
    let why = match engram_session_worktree(record) {
        // A proxy's workdir is the other host's path; TermAl never resolves
        // it here (`engram_unresolved_writers`).
        None if record.remote_id.is_some() => Some(
            "has an UNRESOLVED workdir, which this count does not resolve, so it counts in \
             every worktree"
                .to_owned(),
        ),
        None => Some(
            "has an UNRESOLVED worktree, not resolved yet, so it counts in every one".to_owned(),
        ),
        // A proxy keeps the key an earlier turn start resolved for it.
        Some(worktree) if worktree == root && record.remote_id.is_some() => Some(format!(
            "works in this worktree (its resolved key {worktree})"
        )),
        Some(worktree) if worktree == root => Some("works in this worktree".to_owned()),
        Some(_) => None,
    }
    .or_else(|| {
        (engram_turn_named_root_key(record).as_deref() == Some(root))
            .then(|| "works in it as its claim's named source root".to_owned())
    })
    .or_else(|| {
        let mut places = record
            .engram
            .running_command_worktrees
            .iter()
            .flat_map(|(_, worktrees)| worktrees.iter());
        if places.clone().any(|place| place.as_deref() == Some(root)) {
            Some("runs a command in it".to_owned())
        } else if places.any(Option::is_none) {
            Some("runs a command TermAl could not place, so it counts in every worktree".to_owned())
        } else {
            None
        }
    })?;
    let who = match &record.remote_id {
        Some(remote_id) => format!(
            "session {} ({}), a remote proxy of remote {remote_id},",
            record.session.id, record.session.name
        ),
        None => format!("session {} ({})", record.session.id, record.session.name),
    };
    Some(format!("{who} {why}"))
}

/// Why the session at `other` may write in the worktree with key `root`,
/// naming it, or `None` when it may not.
pub(crate) fn engram_writer_match(inner: &StateInner, other: usize, root: &str) -> Option<String> {
    engram_writer_match_record(&inner.sessions[other], root)
}

/// The other sessions in a turn that may write but whose worktree was not
/// resolved for their workdir yet, by id and workdir: a session whose state
/// was rebuilt in its turn, say. Read under the lock, resolved off it
/// (`engram_resolve_writer_worktrees`) and kept under it again
/// (`engram_note_writer_worktrees`) before writers are counted, so such a
/// session counts where it works rather than in every worktree. A remote
/// proxy session is left out: its workdir is the other host's path, which
/// a local path of the same spelling would match only by coincidence. A
/// turn start may have resolved it already (`EngramHost::turn_starting`);
/// one not resolved keeps counting in every worktree until its next turn
/// start, and the line names it as such (`engram_writer_match`).
fn engram_unresolved_writers(inner: &mut StateInner, except: usize) -> Vec<(String, String)> {
    let StateInner {
        sessions,
        delegations,
        engram_hazard_index,
        ..
    } = inner;
    let (session_index, read_only_cache) = engram_hazard_index.split_refresh_sessions(sessions);
    let mut unresolved = Vec::new();
    for &other in &session_index.active_writer_sessions {
        if other == except {
            continue;
        }
        let record = &sessions[other];
        if record.remote_id.is_none()
            && engram_session_in_turn(record)
            && engram_session_worktree(record).is_none()
            && session_may_write_with_cache(read_only_cache, sessions, delegations, other)
        {
            unresolved.push((record.session.id.clone(), record.session.workdir.clone()));
        }
    }
    unresolved
}

/// Resolves on the file system, never under the state lock, the worktree of
/// each workdir `engram_unresolved_writers` read.
fn engram_resolve_writer_worktrees(
    writers: Vec<(String, String)>,
) -> Vec<(String, String, String)> {
    writers
        .into_iter()
        .map(|(session_id, workdir)| {
            let key = engram_worktree_root(FsPath::new(&workdir));
            (session_id, workdir, key)
        })
        .collect()
}

/// Keeps under the lock each worktree `engram_resolve_writer_worktrees`
/// resolved, on a session that still exists and still has that workdir.
fn engram_note_writer_worktrees(inner: &mut StateInner, resolved: Vec<(String, String, String)>) {
    for (session_id, workdir, key) in resolved {
        if let Some(index) = inner.find_session_index(&session_id) {
            engram_note_session_worktree(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                &workdir,
                key,
            );
        }
    }
}

/// Marks every check of another session that is still open to writes, in a
/// worktree the session at `writer` may write in (`engram_writer_worktrees`),
/// as overlapped: the writer is about to write there, or just did, where the
/// check's snapshots may still read it. Called when the writer starts a turn
/// and whenever it reports a command or an edit, so an overlap is counted
/// while it can matter rather than reconstructed from a timestamp later. A
/// read-only delegation child cannot write. Runs under the state lock, on
/// worktrees resolved before; one never resolved marks every open check.
///
/// A carried check of another session, which stays open for the length of a
/// full gate rather than of one command, is fenced only for what `act` says
/// the writer did (`engram_fence_carried_for_other_session`): its presence in
/// a turn fences none.
pub(crate) fn engram_mark_checks_overlapped_by(
    inner: &mut StateInner,
    writer: usize,
    act: EngramWriterAct<'_>,
) {
    if matches!(act, EngramWriterAct::Presence)
        && inner.sessions[writer].named_root_continuation_pending_provider()
    {
        return;
    }
    let (other_active_check_sessions, other_carried_check_sessions) = {
        let session_index = inner.engram_hazard_index.refresh_sessions(&inner.sessions);
        let active: Vec<usize> = session_index
            .active_turn_check_sessions
            .iter()
            .copied()
            .filter(|&other| other != writer)
            .collect();
        let carried: Vec<usize> = if matches!(act, EngramWriterAct::Presence) {
            Vec::new()
        } else {
            session_index
                .carried_check_sessions
                .iter()
                .copied()
                .filter(|&other| other != writer)
                .collect()
        };
        (active, carried)
    };
    if other_active_check_sessions.is_empty() && other_carried_check_sessions.is_empty() {
        return;
    }
    if !engram_session_may_write_cached(inner, writer) {
        return;
    }
    let worktrees = engram_writer_worktrees(inner, writer);
    if !other_active_check_sessions.is_empty() {
        // Why the writer matched each worktree an open check runs in, named
        // with the session (`engram_writer_match`), read before marking.
        let mut reasons: Vec<(String, String)> = Vec::new();
        for &other in &other_active_check_sessions {
            for check in &inner.sessions[other].engram.active_turn_checks {
                let root = engram_path_key(&check.target.root);
                if check.open_to_writes()
                    && engram_worktrees_may_hold(&worktrees, &root)
                    && !reasons.iter().any(|(known, _)| *known == root)
                {
                    let reason = engram_writer_match(inner, writer, &root).unwrap_or_else(|| {
                        let record = &inner.sessions[writer];
                        format!("session {} ({})", record.session.id, record.session.name)
                    });
                    reasons.push((root, reason));
                }
            }
        }
        if !reasons.is_empty() {
            let did = act.describe();
            let cause = |root: &str| {
                let reason = reasons
                    .iter()
                    .find(|(known, _)| known == root)
                    .map_or("another session", |(_, reason)| reason.as_str());
                format!("{reason}, and it {did}")
            };
            engram_mark_open_turn_checks_in_worktrees(
                inner,
                &other_active_check_sessions,
                &worktrees,
                engram_path_key,
                Some(writer),
                &cause,
            );
        }
    }
    if !other_carried_check_sessions.is_empty() {
        engram_fence_carried_for_other_session(
            inner,
            writer,
            &other_carried_check_sessions,
            &worktrees,
            act,
        );
    }
}

/// Marks as overlapped every check of a turn still open to writes, among
/// `candidates` other than `except`, that ran in one of `worktrees` (every one,
/// for a worktree TermAl could not name). A check carries the worktree it ran
/// in, so this touches no file system. `cause` names what overlapped a check
/// in the worktree with the key it is given.
pub(super) fn engram_mark_open_turn_checks_in_worktrees(
    inner: &mut StateInner,
    candidates: &[usize],
    worktrees: &[Option<String>],
    path_key: fn(&FsPath) -> String,
    except: Option<usize>,
    cause: &dyn Fn(&str) -> String,
) {
    // Detach only candidate rows that actually hold a matching open check: a
    // pending immutable state cut shares every other session row.
    for &other in candidates {
        if Some(other) == except {
            continue;
        }
        let has_matching_open_check =
            inner.sessions[other]
                .engram
                .active_turn_checks
                .iter()
                .any(|check| {
                    check.open_to_writes()
                        && engram_worktrees_may_hold(worktrees, &path_key(&check.target.root))
                });
        if !has_matching_open_check {
            continue;
        }
        for check in &mut inner.sessions[other].engram.active_turn_checks {
            let root = path_key(&check.target.root);
            if check.open_to_writes() && engram_worktrees_may_hold(worktrees, &root) {
                check.note_overlap(|| cause(&root));
            }
        }
    }
}

/// `engram_mark_open_turn_checks_in_worktrees` for every session, and every
/// carried check in `worktrees` fenced with `cause`
/// (`engram_fence_carried_checks`): for a write TermAl itself made there.
fn engram_mark_open_checks_in_worktrees(
    inner: &mut StateInner,
    worktrees: &[Option<String>],
    cause: &str,
) {
    let (active_candidates, carried_candidates) = {
        let session_index = inner.engram_hazard_index.refresh_sessions(&inner.sessions);
        (
            session_index
                .active_turn_check_sessions
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            session_index
                .carried_check_sessions
                .iter()
                .copied()
                .collect::<Vec<_>>(),
        )
    };
    engram_mark_open_turn_checks_in_worktrees(
        inner,
        &active_candidates,
        worktrees,
        engram_path_key,
        None,
        &|_| cause.to_owned(),
    );
    for other in carried_candidates {
        if !inner.sessions[other].engram.carried_checks.is_empty() {
            engram_fence_carried_checks(
                &mut inner.sessions[other],
                worktrees,
                engram_path_key,
                cause,
            );
        }
    }
}

impl EngramTurnCheck {
    /// Marks the check overlapped by what `cause` names, keeping the first
    /// cause it was given: that one already made its outcome unknown.
    fn note_overlap(&mut self, cause: impl FnOnce() -> String) {
        self.overlapped = true;
        if self.overlap_cause.is_none() {
            self.overlap_cause = Some(cause());
        }
    }

    /// When the check's evidence interval closed, on the interference clock:
    /// the latest of its command's end, the completion of its start and end
    /// snapshots and, for a declared check, of its artifact's read, since a
    /// write before any of them may be in what it recorded. `None` while it is
    /// open to writes or any of those instants is unknown, which counts as
    /// still open.
    pub(crate) fn interference_end(&self) -> Option<u64> {
        if self.open_to_writes() {
            return None;
        }
        let end = self.end.as_ref()?;
        let declared_read = match &end.declared {
            Some(reading) => reading.ready_tick()?,
            None => 0,
        };
        Some(
            self.ended_at?
                .max(self.start_basis.ready_tick()?)
                .max(end.end_basis.ready_tick()?)
                .max(declared_read),
        )
    }

    /// Whether a write now could still reach what the check's snapshots see:
    /// the check is running, or one of its snapshots is still being taken,
    /// or, for a declared check, its declaration and artifact are not read
    /// yet. The artifact is git-ignored, so no snapshot can see it change:
    /// this fence is all that keeps a later write out of its result.
    pub(crate) fn open_to_writes(&self) -> bool {
        !self.start_basis.is_ready()
            || self.end.as_ref().is_none_or(|end| {
                !end.end_basis.is_ready()
                    || end
                        .declared
                        .as_ref()
                        .is_some_and(|reading| !reading.is_ready())
            })
    }

    /// Whether an own command whose first start occurred at `started_at`
    /// (`None` when its first-start boundary is unknown) may have overlapped
    /// this check's evidence interval: always while open to writes, and
    /// otherwise whenever the command began no later than `interference_end`.
    pub(crate) fn overlaps_started_at(&self, started_at: Option<u64>) -> bool {
        match (self.interference_end(), started_at) {
            (Some(ended_at), Some(started_at)) => started_at <= ended_at,
            _ => true,
        }
    }
}

/// Whether `record` holds a check of the grant it runs under that is still
/// open to writes, or a carried check not yet fenced
/// (`carried.rs`), which stays open across turns. A grant can
/// end without its report (a compensating close, a project reset), leaving
/// its checks until the next grant clears them; they will never be
/// reported, so they no longer count.
pub(crate) fn engram_has_open_check(record: &SessionRecord) -> bool {
    let engram = &record.engram;
    engram.active_turn_checks.iter().any(|check| {
        runtime_observation_check_owner(record) == Some(check.host_turn_ref.as_str())
            && check.open_to_writes()
    }) || engram.carried_checks.iter().any(|carried| {
        carried.fence.is_none()
            && !carried.ended()
            && (carried.ends_by_report
                || (!carried.launcher_gone
                    && !carried.run_missing
                    && !engram_carried_check_expired(carried, chrono::Utc::now())))
    })
}

// A command's reported location is a fact, separate from whether its arguments
// and claimed source make it eligible for a check. Every reported candidate
// must identify the same exact Git worktree; no claim or later named root is
// a substitute for missing location information. This read runs off the lock.
fn engram_observed_command_worktree(
    command: &EngramCheckCommand,
    workdir: &str,
    directories: Option<&[Option<String>]>,
) -> Option<PathBuf> {
    let one_call;
    let candidates = if let Some(directory) = command.directory.as_ref() {
        one_call = [Some(engram_resolve_shell_move(None, directory)?)];
        &one_call[..]
    } else if let Some(script_root) = engram_absolute_launcher_script_root(command) {
        return script_root.join(".git").exists().then_some(script_root);
    } else {
        directories?
    };
    let mut observed: Option<PathBuf> = None;
    for directory in candidates {
        let resolved =
            engram_resolve_shell_move(Some(workdir), directory.as_deref().unwrap_or(workdir))?;
        let root = engram_worktree_root_path(FsPath::new(&resolved));
        if !root.join(".git").exists()
            || observed
                .as_ref()
                .is_some_and(|prior| engram_exact_path_key(prior) != engram_exact_path_key(&root))
        {
            return None;
        }
        observed = Some(root);
    }
    observed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestRunFinishPolicy {
    Normal,
    ConflictedUnknownOnly,
    Skip,
}

fn peek_test_command_original_start_locked(
    inner: &StateInner,
    index: usize,
    session_id: &str,
    provenance: &EngramObservationProvenance,
    key: &str,
    ran: Option<&str>,
) -> TestCommandOriginalStart {
    if ran.is_none() {
        return TestCommandOriginalStart::None;
    }
    let runtime = test_run_runtime_identity(&inner.sessions[index], provenance);
    let tool = sha256_hex(key.as_bytes());
    if inner
        .test_runs
        .unclassified_commands
        .values()
        .any(|pending| {
            pending.origin.session_id == session_id
                && pending.origin.runtime_identity == runtime
                && pending.origin.runtime_identity.is_some()
                && pending.origin.tool_identity == tool
                && match provenance {
                    EngramObservationProvenance::Runtime {
                        turn_generation, ..
                    } => pending.origin.turn_generation == *turn_generation,
                    EngramObservationProvenance::Claude(origin) => match &origin.origin {
                        ClaudeWorkOrigin::Attempt { turn_generation } => {
                            pending.origin.turn_generation == *turn_generation
                        }
                        ClaudeWorkOrigin::Adopted { .. } | ClaudeWorkOrigin::Unattributed => false,
                    },
                    EngramObservationProvenance::Ambient => true,
                }
        })
    {
        return TestCommandOriginalStart::ThisTurn;
    }
    let current_turn = inner.sessions[index].active_turn_generation;
    let mut found = TestCommandOriginalStart::None;
    for row in inner.test_run_observations.values().filter(|row| {
        row.summary.owner_session_id.as_deref() == Some(session_id)
            && row.runtime_identity == runtime
            && row.runtime_identity.is_some()
            && row.tool_identity == tool
            && row.summary.ended_at.is_none()
            && match provenance {
                EngramObservationProvenance::Runtime {
                    turn_generation, ..
                } => row.turn_generation == *turn_generation,
                EngramObservationProvenance::Claude(origin) => match &origin.origin {
                    ClaudeWorkOrigin::Attempt { turn_generation } => {
                        row.turn_generation == *turn_generation
                    }
                    ClaudeWorkOrigin::Adopted { .. } | ClaudeWorkOrigin::Unattributed => false,
                },
                EngramObservationProvenance::Ambient => true,
            }
    }) {
        if !matches!(provenance, EngramObservationProvenance::Ambient)
            || row.turn_generation == current_turn
        {
            return TestCommandOriginalStart::ThisTurn;
        }
        found = TestCommandOriginalStart::EarlierTurn;
    }
    found
}

impl AppState {
    // Recover only this invocation's original facts, before a first delayed
    // description consumes its saved start. A description without a start
    // creates nothing. An existing EO row's empty credit worktree must never
    // be filled from a later claim, session location or named root.
    fn observed_full_launch_location(
        &self,
        origin: &TestRunCommandOrigin,
        command: Option<&EngramCheckCommand>,
        cwd: Option<&str>,
        fresh: Option<(&str, Option<&[Option<String>]>, &str)>,
    ) -> Option<(PathBuf, String)> {
        let command = command.filter(|command| engram_check_is_launcher_full(command))?;
        let id = origin.execution_id();
        let (workdir, directories, started_at) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(pending) = inner.test_runs.unclassified_commands.get(&id) {
                (
                    pending.workdir.clone(),
                    cwd.map(|directory| vec![Some(directory.to_owned())])
                        .or_else(|| pending.directories.clone()),
                    pending.started_at.clone(),
                )
            } else if let Some(row) = inner.test_run_observations.get(&id) {
                if row.command_fingerprint != EngramHost::check_fingerprint(command)
                    || row.summary.ended_at.is_some()
                    || row.summary.worktree.is_empty()
                {
                    return None;
                }
                return Some((
                    PathBuf::from(&row.summary.worktree),
                    row.summary.started_at.clone()?,
                ));
            } else {
                let (workdir, directories, at) = fresh?;
                (
                    workdir.to_owned(),
                    directories.map(|places| places.to_vec()),
                    at.to_owned(),
                )
            }
        };
        engram_observed_command_worktree(command, &workdir, directories.as_deref())
            .map(|root| (root, started_at))
    }

    /// A command started in `session_id`: `ran` is the command line the
    /// runtime says runs, when it says, and `cwd` where, when it says. While
    /// an ordinary observation owns the turn and its claimed source, a
    /// recognised test of the session's worktree (`engram_check_worktree`)
    /// starts a check, with its source snapshot taken at once on its own
    /// thread, and a command that may write in a check's worktree marks that check, while still
    /// open to writes, as overlapped (`engram_mark_own_checks_for_command`):
    /// one that only reads, or runs in another worktree, does not. Outside
    /// that source owner the execution still has its ordinary factual record,
    /// but no source snapshots or verification authority are invented.
    ///
    /// A runtime may start the same command more than once (ACP reports
    /// pending, then in progress), giving what it runs or where only in one
    /// of them: its key's last reported directory stands until another is
    /// reported, a start that gives no command line (a title alone) leaves
    /// the command as another start named it, one that gives a line names
    /// what runs now, and a check stands only while it still names the same
    /// test in the same place.
    ///
    /// A runtime that reports no directory (Claude) may run its commands in
    /// one shell that keeps a `cd`: such a command is judged from the workdir
    /// and from where the commands before it left that shell
    /// (`engram_command_directories`), a `cd` counting once its command has
    /// run; where TermAl could not follow them no check is kept.
    /// Treats `key` as a provider-supplied explicit ID (`Some(key)`); ID-less
    /// fallback callers must use `note_engram_command_started_with_card` with
    /// `explicit_id: None`.
    pub(crate) fn note_engram_command_started(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        ran: Option<&str>,
        cwd: Option<&str>,
    ) {
        self.note_engram_command_started_with_card(
            session_id,
            provenance,
            None,
            None,
            key,
            Some(key),
            false,
            false,
            ran,
            cwd,
            engram_interference_tick(),
            &mut || Ok(()),
        )
        .expect("a start without a transcript update cannot fail");
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn note_engram_command_started_with_card(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        reported_start_provenance: Option<&EngramObservationProvenance>,
        producing_runtime: Option<&RuntimeToken>,
        key: &str,
        explicit_id: Option<&str>,
        is_acp_progress_update: bool,
        reported_command_conflicted: bool,
        ran: Option<&str>,
        cwd: Option<&str>,
        observed_interference_tick: u64,
        publish_card: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        // Observe this command's boundary before off-lock target/capture work.
        // The launcher still must start at or after this correlated event, and
        // the caller-supplied interference tick preserves this first-start
        // boundary even if a closing capture settles during command-card
        // updates or off-lock resolution.
        let started_at = engram_command_started_at();
        // The Claude reader records commands only from its Bash tool. Other
        // readers supply Ambient provenance, which establishes no dialect.
        let dialect = match provenance {
            EngramObservationProvenance::Claude(_) => EngramShellDialect::Bash,
            EngramObservationProvenance::Ambient | EngramObservationProvenance::Runtime { .. } => {
                EngramShellDialect::Unknown
            }
        };
        let recognised = ran.and_then(|ran| engram_check_command_in(ran, dialect));
        let focused_launch = recognised
            .is_none()
            .then(|| ran.and_then(|line| engram_observed_focused_launch(line, provenance)))
            .flatten();
        let deferred_launcher = recognised
            .as_ref()
            .filter(|cmd| EngramHost::launcher_arguments(cmd).is_some())
            .or(focused_launch.as_ref())
            .cloned();
        // A runtime that reports no directory may run its commands in one
        // shell, which keeps a `cd` for the commands after it.
        let shell_move = match (cwd, ran) {
            (None, Some(ran)) => engram_shell_move(ran),
            _ => EngramShellMove::Stays,
        };
        // What this key's earlier starts said and where the command may run,
        // read under a brief lock, so the test's target can be resolved on
        // the file system off it.
        let (
            session_agent,
            workdir,
            local_project_root,
            credit_root,
            bound_work,
            other_roots_read,
            runtime,
            reported,
            places,
            write_places,
            position,
            started,
            child,
            turn_generation,
            unresolved_writers,
            test_run_origin,
            prior_detached_notice,
            pre_acp_progress_target,
            acp_progress_retained_input,
            mut provisional_launcher_guard,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                drop(inner);
                return publish_card();
            };
            let still_live_in_worktrees_pre = inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(running, _)| running == key);
            let already_running_pre = inner.sessions[index]
                .engram
                .running_command_keys
                .contains_key(key)
                || still_live_in_worktrees_pre;
            let pre_attribution = ReportedStartAttribution::resolve(
                &inner.sessions[index],
                provenance,
                reported_start_provenance,
                producing_runtime,
            );
            let is_acp_start_pre = pre_attribution
                .as_ref()
                .is_some_and(|attr| attr.provider.acp_runtime().is_some());
            let has_entry_pre = pre_attribution.as_ref().is_some_and(|attr| {
                inner.engram_reported_command_starts.has_entry(
                    session_id,
                    attr.provider,
                    attr.runtime.as_ref(),
                    key,
                )
            });
            let allow_pre_deferred_launcher = if is_acp_start_pre {
                !reported_command_conflicted
                    && !is_acp_progress_update
                    && !already_running_pre
                    && !has_entry_pre
            } else {
                !reported_command_conflicted
            };
            let acp_progress_needs_retained = is_acp_progress_update
                && !reported_command_conflicted
                && explicit_command_id(key, explicit_id).is_some()
                && (live_partial_continuation_frame(ran, cwd) || !still_live_in_worktrees_pre);
            let pre_acp_progress_target = acp_progress_needs_retained
                .then(|| {
                    capture_live_continuation_target(
                        &inner,
                        index,
                        session_id,
                        key,
                        pre_attribution.as_ref(),
                        Some(ran),
                    )
                })
                .flatten();
            let can_describe_pre_launcher = if is_acp_start_pre {
                !reported_command_conflicted
                    && is_acp_progress_update
                    && (still_live_in_worktrees_pre
                        || pre_acp_progress_target
                            .as_ref()
                            .is_some_and(|target| target.was_worktree_evicted))
                    && pre_attribution.as_ref().is_some_and(|attr| {
                        inner
                            .engram_reported_command_starts
                            .live_entry_allows_placement_update(
                                session_id,
                                attr.provider,
                                attr.runtime.as_ref(),
                                key,
                                attr.turn_generation,
                                attr.completion_turn_generation,
                                still_live_in_worktrees_pre,
                                ran,
                            )
                    })
            } else {
                !reported_command_conflicted
            };
            let acp_progress_retained_input = pre_acp_progress_target.as_ref().and_then(|target| {
                inner
                    .engram_reported_command_starts
                    .unsettled_late_placement_context(
                        session_id,
                        target.attribution.provider,
                        target.attribution.runtime.as_ref(),
                        key,
                    )
                    .and_then(|context| {
                        if target.was_worktree_evicted {
                            Some(context.reinstatement_placement_input(
                                cwd,
                                ran,
                                &inner.sessions[index].session.workdir,
                            ))
                        } else {
                            context.late_placement_input(
                                cwd,
                                ran,
                                &inner.sessions[index].session.workdir,
                            )
                        }
                    })
            });
            let (
                session_agent,
                workdir,
                local_project_root,
                named_root,
                work_ref,
                other_root_read,
                runtime,
                reported,
                directories,
                places,
                position,
                mediated_check,
                has_child_binding_shape,
                turn_generation,
                mut test_run_origin,
                prior_detached_notice,
            ) = {
                let record = &inner.sessions[index];
                let engram = &record.engram;
                // Work of another turn, of a turn no prompt owns or of a replaced
                // runtime is attributed to no grant, though the session may hold
                // one (`claude/outstanding_work.rs`). Read here to resolve the
                // target off the lock; decided again under it below.
                let mediated = engram.work_binding.is_some()
                    && runtime_observation_check_owner(record).is_some()
                    && claude_observation_disposition(record, provenance)
                        == ClaudeObservationDisposition::Current;
                let local_project_root = engram_local_project_root(
                    &inner.projects,
                    record.session.project_id.as_deref(),
                );
                (
                    record.session.agent,
                    record.session.workdir.clone(),
                    local_project_root,
                    // A turn whose claim names a source root credits tests there.
                    engram.observed_source_root().map(|turn_root| {
                        (
                            PathBuf::from(&turn_root.root),
                            turn_root.common_dir_key.clone(),
                        )
                    }),
                    engram.work_binding.as_ref().map(|binding| {
                        engram
                            .observed_source_root()
                            .map_or_else(|| binding.work_id.clone(), |root| root.short_ref.clone())
                    }),
                    (mediated && recognised.is_some())
                        .then(|| EngramOtherRootNoticeRead::capture(&inner, index))
                        .flatten(),
                    record.runtime.runtime_token(),
                    cwd.map(str::to_owned)
                        .or_else(|| engram.running_command_keys.get(key).cloned().flatten()),
                    engram_command_directories(record, key, cwd),
                    engram_command_write_places(record, key, cwd),
                    engram_shell_position(record, key),
                    mediated.then(|| {
                        engram
                            .active_turn_checks
                            .iter()
                            .find(|check| check.key == key && check.end.is_none())
                            .map(|check| check.command.clone())
                    }),
                    Self::engram_session_has_child_binding_shape_locked(&inner, session_id),
                    record.active_turn_generation,
                    TestRunCommandOrigin::capture(&inner, index, provenance, key),
                    engram.pending_detached_launcher_notices.get(key).cloned(),
                )
            };
            let launcher = deferred_launcher.as_ref();
            let (matched_pre_launcher, provisional_launcher_guard) = if can_describe_pre_launcher
                && let Some(command) = launcher
            {
                test_run_origin.describe_deferred_launcher_provisional(&inner, provenance, command)
            } else {
                (false, None)
            };
            // Non-launcher checks (including declarations resolved off-lock)
            // also need to remember writers that settle before installation.
            // Never publish a committed LauncherPlan onto a shared unclassified
            // start or deferred exposure for a conflicted, duplicate, or
            // unconfirmed ACP frame before Lock 2 admits it.
            let needs_exposure = (ran.is_none()
                && (!is_acp_start_pre || allow_pre_deferred_launcher))
                || (mediated_check.is_some() && launcher.is_none())
                || (launcher.is_some() && !matched_pre_launcher && allow_pre_deferred_launcher);
            if needs_exposure
                && !(matches!(provenance, EngramObservationProvenance::Claude(_))
                    && test_run_origin.take_frame_start(&mut inner))
            {
                test_run_origin.track_deferred_start(
                    &mut inner,
                    allow_pre_deferred_launcher.then_some(launcher).flatten(),
                );
            }
            // Only a recognised test can start a check that counts the
            // other writers in a turn now (`engram_other_writer_cause_cached`).
            let unresolved_writers = if recognised.is_some() {
                engram_unresolved_writers(&mut inner, index)
            } else {
                Vec::new()
            };
            (
                session_agent,
                workdir,
                local_project_root,
                named_root,
                work_ref,
                other_root_read,
                runtime,
                reported,
                directories,
                places,
                position,
                mediated_check,
                has_child_binding_shape,
                turn_generation,
                unresolved_writers,
                test_run_origin,
                prior_detached_notice,
                pre_acp_progress_target,
                acp_progress_retained_input,
                provisional_launcher_guard,
            )
        };
        // A visible Running card can race a registration. The original
        // launch now carries its plan, even on a repeated ACP start. Publish
        // outside the state lock, before any filesystem work or snapshots.
        publish_card()?;
        // Where the command's `cd` leads, from where its shell is presumed to
        // be; it moves the shell only once the command has run. A line TermAl
        // cannot follow loses the shell among the places its changes lead to.
        let moving_to = match &shell_move {
            EngramShellMove::To(to) => engram_resolve_shell_move(position.as_deref(), to),
            _ => None,
        };
        let loss = engram_line_lost_move(&shell_move, ran, position.is_some());
        // The session's worktree and those the command may write in, resolved
        // here off the lock, for overlap marking under it.
        let workdir_worktree = engram_worktree_root(FsPath::new(&workdir));
        let mut worktrees = engram_command_worktrees(&workdir, &write_places, ran, loss.as_ref());
        let acp_progress_restored_unplaced = acp_progress_retained_input
            .as_ref()
            .is_some_and(|input| input.restored_unplaced);
        let acp_progress_retained_overflowed = acp_progress_retained_input
            .as_ref()
            .is_some_and(|input| input.overflowed);
        let acp_progress_retained_worktrees =
            acp_progress_retained_input.map(resolve_late_retained_worktrees);
        let resolved_writers = engram_resolve_writer_worktrees(unresolved_writers);
        let mediated = started.is_some();
        // A line no built-in recognises may be a declared test command of the
        // worktree it runs in (`engram/declared_tests/commands.rs`), bound here at its
        // start, off the lock. Only a worktree holding a declaration is read
        // further. The other writers in a turn are not resolved for it first:
        // one left unresolved counts in every worktree, which can only make
        // the check unknown.
        let (mut declared, declaration_line) = if mediated && recognised.is_none() {
            engram_declared_start(
                ran,
                FsPath::new(&workdir),
                places.as_deref(),
                credit_root
                    .as_ref()
                    .map(|(root, common_dir_key)| (root.as_path(), common_dir_key.as_str())),
            )
        } else {
            (None, None)
        };
        let target = started.and_then(|started| {
            if let Some((command, target, _)) = &declared {
                return Some((workdir.clone(), command.clone(), target.clone()));
            }
            let command = match ran {
                Some(_) => recognised.clone()?,
                None => started?,
            };
            // Where the shell cannot be followed, no check can say where it
            // ran, unless the line names its own directory.
            let target = engram_check_worktree_from(
                &command,
                FsPath::new(&workdir),
                places.as_deref(),
                credit_root
                    .as_ref()
                    .map(|(root, common_dir_key)| (root.as_path(), common_dir_key.as_str())),
            )?;
            Some((workdir.clone(), command, target))
        });
        // Visibility is independent of a work grant. Reuse only the existing
        // recognition boundary; this extra declared read cannot admit credit.
        let mut visibility_declared = if !mediated && recognised.is_none() {
            engram_declared_start(ran, FsPath::new(&workdir), places.as_deref(), None).0
        } else {
            None
        };
        let applied = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_session_index(session_id)
                .map(|index| inner.sessions[index].project_environment.clone())
                .unwrap_or_default()
        };
        for (_, _, binding) in declared.iter_mut().chain(visibility_declared.iter_mut()) {
            applied.bind(binding);
        }
        // Resolve off-lock launch locations and observed roots before the
        // authoritative final lock decides admission, without mutating
        // `test_run_observations` or `unclassified_commands` until that same
        // lock accepts the start.
        let original_launch_location =
            self.observed_full_launch_location(&test_run_origin, recognised.as_ref(), cwd, None);
        let fresh_launch_location = self.observed_full_launch_location(
            &test_run_origin,
            recognised.as_ref(),
            cwd,
            Some((&workdir, places.as_deref(), &started_at)),
        );
        let check_exposure = target
            .as_ref()
            .and_then(|_| test_run_origin.check_start_exposure());
        let observation_command = recognised
            .as_ref()
            .or_else(|| declared.as_ref().map(|(command, _, _)| command))
            .or_else(|| visibility_declared.as_ref().map(|(command, _, _)| command));
        let launch_observation = focused_launch.filter(|_| observation_command.is_none());
        let prepared_test_run_start =
            observation_command
                .or(launch_observation.as_ref())
                .map(|command| {
                    // The same start's validated target is also the observation's
                    // source. A named linked root must not be resolved again as the
                    // session worktree, nor lent to a different command.
                    let observed_root = match target.as_ref() {
                        Some((_, validated_command, target)) => {
                            (validated_command == command).then(|| target.root.clone())
                        }
                        None if launch_observation.is_some() => {
                            engram_launcher_observation_worktree(
                                command,
                                FsPath::new(&workdir),
                                places.as_deref(),
                                test_run_origin.source_root.as_ref(),
                            )
                            .map(|target| target.root)
                            .or_else(|| {
                                engram_project_launcher_worktree(
                                    command,
                                    FsPath::new(&workdir),
                                    local_project_root.as_deref().map(FsPath::new),
                                    places.as_deref(),
                                )
                            })
                        }
                        None => engram_observed_check_root(
                            command,
                            FsPath::new(&workdir),
                            places.as_deref(),
                            test_run_origin.source_root.as_ref(),
                        )
                        .or_else(|| {
                            engram_project_launcher_worktree(
                                command,
                                FsPath::new(&workdir),
                                local_project_root.as_deref().map(FsPath::new),
                                places.as_deref(),
                            )
                        }),
                    };
                    test_run_origin.resolve_possible_launcher_roots(
                        command,
                        FsPath::new(&workdir),
                        write_places.possible_directories(),
                    );
                    let declared_binding = declared
                        .as_ref()
                        .map(|(_, _, binding)| binding.clone())
                        .or_else(|| {
                            visibility_declared
                                .as_ref()
                                .map(|(_, _, binding)| binding.clone())
                        });
                    (
                        command.clone(),
                        observed_root.unwrap_or_default(),
                        declared_binding,
                    )
                });
        #[cfg(test)]
        TEST_ENGRAM_COMMAND_START_TIMING.with(|slot| {
            if let Some((now, next)) = slot.borrow_mut().as_mut()
                && let Some(next) = next.take()
            {
                *now = next;
            }
        });
        // A recognised test of a mediated turn that gets no check is told
        // why, once, before the agent's next prompt
        // (`engram_uncredited_test_line_for_agent`); so is a test run after another
        // command on its line, or after the one-call form's `pushd` with
        // something the form does not take (`engram_embedded_test`,
        // `EngramNearMiss`), never a check at all.
        let credit = credit_root
            .as_ref()
            .map(|(root, common_dir_key)| (root.as_path(), common_dir_key.as_str()));
        // Resolve candidate places off-lock, but leave the optional held-claim
        // service read to a lifetime-owned worker after this frame is applied.
        let other_claim_notice = other_roots_read
            .zip(bound_work)
            .and_then(|(mut read, bound)| {
                let command = recognised.as_ref().filter(|_| mediated && !child)?;
                read.roots.retain(|entry| {
                    engram_check_worktree_from(
                        command,
                        FsPath::new(&workdir),
                        places.as_deref(),
                        Some((FsPath::new(&entry.root), entry.common_dir_key.as_str())),
                    )
                    .is_some()
                });
                Some((read, bound, target.is_some()))
            });
        let withheld_line = {
            if !mediated {
                None
            } else if let Some(check) = recognised.as_ref() {
                target
                    .is_none()
                    .then(|| {
                        engram_uncredited_test_line_for_agent(
                            check,
                            None,
                            &workdir,
                            places.as_deref(),
                            credit,
                            child,
                            reported.is_some(),
                            session_agent,
                        )
                    })
                    .flatten()
            } else {
                ran.and_then(|ran| Some((engram_embedded_test(ran)?, EngramNearMiss::of(ran))))
                    .and_then(|(check, near_miss)| {
                        engram_uncredited_test_line_for_agent(
                            &check,
                            Some(near_miss),
                            &workdir,
                            places.as_deref(),
                            credit,
                            child,
                            reported.is_some(),
                            session_agent,
                        )
                    })
            }
        };
        let unsupported_focused = if mediated && recognised.is_none() {
            let effective = ran.map(|ran| (ran, dialect)).or_else(|| {
                cwd.and_then(|_| {
                    prior_detached_notice
                        .as_ref()
                        .and_then(|(saved_cmd, _, _)| saved_cmd.as_ref())
                        .map(|(saved_ran, saved_dialect)| (saved_ran.as_str(), *saved_dialect))
                })
            });
            effective.and_then(|(line, line_dialect)| {
                engram_unsupported_focused_feedback_with(line, line_dialect, || {
                    engram_focused_launcher_kind_for_command(
                        line,
                        FsPath::new(&workdir),
                        places.as_deref(),
                    )
                })
            })
        } else {
            None
        };
        #[cfg(test)]
        if let Some(hook) = TEST_ENGRAM_AFTER_START_RESOLUTION.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        let admitted_for_test_runs = (|| -> bool {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // Before any writer is counted below, in this same hold of the lock.
            engram_note_writer_worktrees(&mut inner, resolved_writers);
            let Some(index) = inner.find_session_index(session_id) else {
                return false;
            };
            // Whether the session's grant may take this command, decided in the
            // section that applies it.
            let disposition = claude_observation_disposition(&inner.sessions[index], provenance);
            let diagnostics_enabled = ordinary_runtime_observation_enabled(&inner, session_id);
            let still_live_in_worktrees = inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(running, _)| running == key);
            let already_running = inner.sessions[index]
                .engram
                .running_command_keys
                .contains_key(key)
                || still_live_in_worktrees;
            let post_attribution = ReportedStartAttribution::resolve(
                &inner.sessions[index],
                provenance,
                reported_start_provenance,
                producing_runtime,
            );
            // When a status-bearing ACP progress update carries a partial live
            // continuation (`cwd`-only or `ran`-only) or reinstates a
            // `WorktreeEvicted` entry (including unchanged command without `cwd`
            // or status-only `in_progress`), merge precomputed retained/known
            // worktrees once the exact same open entry, key owner, attached
            // runtime token, turn generation, and execution_id are revalidated
            // under this lock. Under uncertainty never merge a stale snapshot,
            // never mark new places covered, and never promote an unconfirmed
            // evicted entry to `LiveOwner`.
            let verified_explicit_id = explicit_command_id(key, explicit_id);
            let acp_progress_needs_retained = is_acp_progress_update
                && !reported_command_conflicted
                && verified_explicit_id.is_some()
                && (live_partial_continuation_frame(ran, cwd) || !still_live_in_worktrees);
            let acp_progress_retained_confirmed = acp_progress_needs_retained
                && pre_acp_progress_target.as_ref().is_some_and(|target| {
                    confirm_live_continuation_target(
                        &inner,
                        index,
                        session_id,
                        key,
                        target,
                        post_attribution.as_ref(),
                        still_live_in_worktrees,
                        Some(ran),
                    )
                });
            let acp_progress_uncertain = acp_progress_needs_retained
                && !acp_progress_retained_confirmed
                && post_attribution.as_ref().is_some_and(|attr| {
                    attr.provider.acp_runtime().is_some()
                        && inner
                            .engram_reported_command_starts
                            .has_open_acp_progress_continuation_start(
                                session_id,
                                attr.provider,
                                attr.runtime.as_ref(),
                                key,
                                attr.turn_generation,
                                attr.completion_turn_generation,
                                still_live_in_worktrees,
                                ran,
                            )
                });
            let is_acp_start = post_attribution
                .as_ref()
                .is_some_and(|attr| attr.provider.acp_runtime().is_some());
            let tracked_acp_key_after_slot_loss = !still_live_in_worktrees
                && verified_explicit_id.is_some()
                && is_acp_start
                && (is_acp_progress_update
                    || already_running
                    || post_attribution.as_ref().is_some_and(|attr| {
                        inner.engram_reported_command_starts.has_entry(
                            session_id,
                            attr.provider,
                            attr.runtime.as_ref(),
                            key,
                        )
                    }));
            let refused_acp_reinstatement = (reported_command_conflicted && is_acp_start)
                || (!still_live_in_worktrees
                    && !acp_progress_retained_confirmed
                    && tracked_acp_key_after_slot_loss);
            if acp_progress_retained_confirmed
                && let Some(retained_worktrees) = acp_progress_retained_worktrees
            {
                merge_worktrees_dedup(&mut worktrees, retained_worktrees);
            }
            let acp_reinstatement_overflowed = acp_progress_retained_confirmed
                && pre_acp_progress_target
                    .as_ref()
                    .is_some_and(|target| target.was_worktree_evicted)
                && acp_progress_retained_overflowed;
            let existing_live_overflow_wildcard = still_live_in_worktrees
                && inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(running, wts)| running == key && wts.iter().any(Option::is_none))
                && post_attribution.as_ref().is_some_and(|attr| {
                    inner
                        .engram_reported_command_starts
                        .live_entry_allows_placement_update(
                            session_id,
                            attr.provider,
                            attr.runtime.as_ref(),
                            key,
                            attr.turn_generation,
                            attr.completion_turn_generation,
                            true,
                            ran,
                        )
                });
            // Any session's command may write, under a check another session
            // still has open in a worktree the command runs in.
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            engram_note_session_worktree(record, &workdir, workdir_worktree);
            // A place TermAl cannot name counts where the session works.
            let (mut worktrees, unplaced) = engram_place_command_worktrees(record, worktrees);
            // A command that only reads writes nowhere: it is kept as running,
            // so its end is known to have had a start, with no place to write in.
            let reads_only = engram_session_command_reads_only(record, ran);
            // When a confirmed WorktreeEvicted reinstatement lost retained places
            // past the per-entry retention cap, preserve known roots and append
            // one wildcard `None` AFTER ordinary `engram_place_command_worktrees`
            // so both immediate peer fencing and restored `running_command_worktrees`
            // protect omitted worktrees, without ever recording `None` as concrete
            // coverage for any specific worktree.
            let (concrete_worktrees_for_coverage, retention_overflow_wildcard) =
                apply_retention_overflow_wildcard(
                    &mut worktrees,
                    reads_only,
                    acp_reinstatement_overflowed,
                    existing_live_overflow_wildcard,
                );
            let mut acp_start_ambiguous_for_test_runs = false;
            let command_started_at = if refused_acp_reinstatement {
                // Reinstatement proof failed (e.g., Ambiguous/Settled/Abandoned/
                // PriorTurn state, history-eviction watermark, provider conflict,
                // or post-flush mismatch): never insert a raw worktree slot,
                // promote LiveOwner, or enrich/consume an original or successor
                // entry, while still fencing this frame's independently reported
                // location below. For non-conflicted duplicate/contradictory
                // starts against a same-turn proved evicted entry, mark it
                // Ambiguous without creating a raw slot.
                let started = record.engram.running_command_started_at.get(key).copied();
                if !reported_command_conflicted
                    && let (Some(attribution), Some(explicit_id)) =
                        (post_attribution.as_ref(), verified_explicit_id)
                {
                    inner
                        .engram_reported_command_starts
                        .mark_evicted_or_reused_unsettled_ambiguous_if_proved(
                            session_id,
                            attribution.provider,
                            attribution.runtime.as_ref(),
                            explicit_id,
                            attribution.turn_generation,
                            attribution.completion_turn_generation,
                            is_acp_progress_update,
                        );
                }
                started
            } else {
                let (started_at, evicted_worktree_key) = engram_note_command_worktrees(
                    record,
                    key,
                    if reads_only {
                        Vec::new()
                    } else {
                        worktrees.clone()
                    },
                    (!already_running).then_some(observed_interference_tick),
                );
                if let Some(evicted) = evicted_worktree_key {
                    inner
                        .engram_reported_command_starts
                        .note_worktree_evicted(session_id, &evicted);
                }
                // Record reported-start ownership only after `key` has actually been
                // placed in `running_command_worktrees`, so restoring `LiveOwner` for
                // an evicted ACP `pending` -> `in_progress` continuation always matches
                // actual live worktree placement.
                if let Some(attribution) = post_attribution {
                    let execution_id = attribution.runtime.as_ref().zip(verified_explicit_id).map(
                        |(token, id)| {
                            test_run_command_execution_id(
                                &inner.sessions[index],
                                &EngramObservationProvenance::Runtime {
                                    token: token.clone(),
                                    turn_generation: attribution.turn_generation,
                                },
                                id,
                            )
                        },
                    );
                    let record_covered =
                        !reads_only && !acp_progress_uncertain && !reported_command_conflicted;
                    let allow_acp_progress_continuation = is_acp_progress_update
                        && !reported_command_conflicted
                        && (still_live_in_worktrees || acp_progress_retained_confirmed);
                    let attr_provider = attribution.provider;
                    let attr_runtime = attribution.runtime.clone();
                    inner.engram_reported_command_starts.note_start(
                        session_id,
                        attribution.provider,
                        attribution.runtime,
                        key,
                        verified_explicit_id,
                        attribution.turn_generation,
                        if acp_progress_uncertain || reported_command_conflicted {
                            None
                        } else {
                            ran
                        },
                        still_live_in_worktrees,
                        allow_acp_progress_continuation,
                        execution_id,
                        if record_covered {
                            concrete_worktrees_for_coverage
                        } else {
                            Vec::new()
                        },
                        record_covered && unplaced,
                        (!acp_progress_uncertain && !reported_command_conflicted)
                            .then_some(cwd)
                            .flatten(),
                        Some(&workdir),
                        Some(write_places.clone()),
                    );
                    if is_acp_start && verified_explicit_id.is_some() {
                        acp_start_ambiguous_for_test_runs =
                            !inner.engram_reported_command_starts.has_unsettled_entry(
                                session_id,
                                attr_provider,
                                attr_runtime.as_ref(),
                                key,
                            );
                    }
                } else {
                    inner
                        .engram_reported_command_starts
                        .note_unattributed_worktree_start(session_id, key);
                }
                started_at
            };
            let record = &mut inner.sessions[index];
            // The holder's own command where one of its carried checks runs, or
            // any writing command TermAl cannot place, fences its open carried
            // checks, unless it only reads.
            engram_fence_carried_for_own_command(
                record,
                &worktrees,
                ran,
                unplaced
                    || retention_overflow_wildcard
                    || (acp_progress_retained_confirmed && acp_progress_restored_unplaced),
            );
            // Outstanding Claude work keeps every place its command was placed,
            // and what it may have written under there since it was registered is
            // reconciled with it (`claude_interference.rs`).
            let placed = !reads_only && record.claude_outstanding.holds(key);
            if placed {
                record.claude_outstanding.place(key, &worktrees);
            }
            // A replaced runtime's shell is not the session's: its `cd` moves
            // nothing the session's commands start from. A refused or ambiguous
            // ACP frame must not overwrite an existing pending move of `key`.
            if disposition != ClaudeObservationDisposition::Replaced {
                if refused_acp_reinstatement || acp_start_ambiguous_for_test_runs {
                    engram_note_refused_shell_move(record, &runtime, shell_move, moving_to, loss);
                } else {
                    engram_note_shell_move(
                        record,
                        key,
                        &runtime,
                        shell_move,
                        (position.as_deref(), moving_to),
                        loss,
                    );
                }
            }
            if disposition == ClaudeObservationDisposition::Current
                && let Some(EngramUncreditedLine::Placement(line)) = withheld_line.as_ref()
            {
                record.engram.set_pending_source_root_line(line.clone());
            }
            // A disabled declaration is told once for each content it has.
            if disposition == ClaudeObservationDisposition::Current
                && let Some((sha256, line)) = declaration_line
            {
                let told = format!("{sha256}\n{line}");
                if record.engram.declaration_disabled_told.as_deref() != Some(told.as_str()) {
                    record.engram.set_pending_source_root_line(line);
                    record.engram.declaration_disabled_told = Some(told);
                }
            }
            // Outstanding Claude work whose scope grew fences what it may overlap
            // first, so the checks it reaches keep its cause.
            if placed {
                engram_reconcile_claude_work(&mut inner, index, &[key.to_owned()]);
            }
            // A carried check of another session is fenced for this command
            // where it may write, unless it only reads.
            engram_mark_checks_overlapped_by(
                &mut inner,
                index,
                EngramWriterAct::Command {
                    worktrees: &worktrees,
                    ran,
                    unplaced: unplaced || retention_overflow_wildcard,
                },
            );
            if refused_acp_reinstatement {
                drop(provisional_launcher_guard.take());
                let record = &mut inner.sessions[index];
                engram_mark_own_checks_for_command(
                    record,
                    key,
                    &worktrees,
                    reads_only,
                    false,
                    command_started_at,
                    "started",
                );
                return false;
            }
            let allow_test_run = !acp_start_ambiguous_for_test_runs;
            if allow_test_run && let Some(command) = deferred_launcher.as_ref() {
                test_run_origin.commit_deferred_launcher_plan(
                    &inner,
                    provenance,
                    command,
                    &mut provisional_launcher_guard,
                );
            }
            drop(provisional_launcher_guard.take());
            let original_start = peek_test_command_original_start_locked(
                &inner, index, session_id, provenance, key, ran,
            );
            let has_original_start = original_start != TestCommandOriginalStart::None;
            // An Ambient description may select an older or ambiguous original
            // start. If the exact original was not recoverable above, do not
            // substitute this frame's timestamp or current turn identity.
            let launch_location = original_launch_location.or_else(|| {
                (!has_original_start)
                    .then_some(fresh_launch_location)
                    .flatten()
            });
            // A foreign or unattributed command may write under the session's
            // open checks, so it still marks overlap. It cannot start a check or
            // claim a running key for the current ordinary observation owner
            // (`claude/outstanding_work.rs`).
            // Recognition belongs to this existing start owner for every harness.
            // An ordinary trace records the same facts without requiring a grant.
            // A built-in recognition wins; otherwise the declaration bound at
            // this start (with or without a claimed work binding) names the
            // check, so its end finds the same entry.
            let observed_command = recognised
                .as_ref()
                .or_else(|| declared.as_ref().map(|(command, _, _)| command))
                .or_else(|| visibility_declared.as_ref().map(|(command, _, _)| command));
            let observed_declaration = declared
                .as_ref()
                .map(|(_, _, binding)| binding)
                .or_else(|| visibility_declared.as_ref().map(|(_, _, binding)| binding));
            observe_runtime_unadmitted_recognized_command(
                &mut inner.sessions[index],
                provenance,
                &EngramRecorderObservation::CommandStarted { key, ran, cwd },
                observed_command,
                observed_declaration,
            );
            if disposition != ClaudeObservationDisposition::Current {
                for check in &mut inner.sessions[index].engram.active_turn_checks {
                    if check.overlaps_started_at(command_started_at) {
                        check.note_overlap(|| {
                            format!(
                                "{}, which its ordinary observation does not own, started",
                                engram_session_command_label(key)
                            )
                        });
                    }
                }
                claude_exclude_observation(
                    &mut inner.sessions[index],
                    disposition,
                    provenance,
                    &EngramRecorderObservation::CommandStarted { key, ran, cwd },
                );
                return allow_test_run;
            }
            let record = &mut inner.sessions[index];
            if diagnostics_enabled
                && record.runtime.runtime_token() == runtime
                && record.active_turn_generation == turn_generation
                && record.session.workdir == workdir
                && (target.is_none()
                    || record.engram.work_binding.is_none()
                    || runtime_observation_check_owner(record).is_none())
                && let Some((root, original_start)) = launch_location
            {
                // Location uncertainty excludes a later invocation from taking
                // this run. It never supplies source snapshots or test credit.
                engram_note_observed_launch_location(record, &root, &original_start);
            }
            // The ordinary execution record above keeps the original start even
            // without a claimed source. That absence is not a provider gate, and
            // a later binding cannot manufacture its missing source snapshots.
            if record.engram.work_binding.is_none()
                || runtime_observation_check_owner(record).is_none()
            {
                return allow_test_run;
            }
            if original_start == TestCommandOriginalStart::ThisTurn
                && !record.engram.running_command_keys.contains_key(key)
            {
                // A repeated description of an already observed invocation can
                // refine its facts, but cannot become a new measured start. An
                // earlier turn's unended start does not count: this turn's start
                // forgot that turn's running commands, so a start of this key now
                // is measured as this turn's own.
                return allow_test_run;
            }
            let host_turn_ref = runtime_observation_check_owner(record)
                .map(str::to_owned)
                .expect("observation owner checked above");
            let starting_execution_id =
                test_run_command_execution_id(&inner.sessions[index], provenance, key);
            let other_writer = target.as_ref().and_then(|(_, _, target)| {
            let root = plain_writer_root(&target.root);
            engram_other_writer_cause_cached(&mut inner, index, &root).or_else(|| {
                check_exposure.as_ref()
                    .is_some_and(|start| start.overlapped(&inner, &root))
                    .then(|| "another session's detached plain worker overlapped this check as it started".to_owned())
            })
        });
            let provenance = engram_turn_root_capture_locked(&inner, session_id);
            // Retained Claude work that may overlap the check from its start: the
            // session's own restricting work, or another or a deleted session's
            // that may write in its worktree, except the exact call of a
            // recognised simple full gate for the check it starts
            // (`claude_interference.rs`).
            let restricted_by = target.as_ref().and_then(|(_, command, target)| {
                engram_claude_start_cause(
                    &mut inner,
                    index,
                    key,
                    command,
                    &engram_path_key(&target.root),
                )
            });
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            let current_runtime = record.runtime.runtime_token();
            // Another command of the session still running may write under a
            // check this command starts, where it may write at all. A Codex test
            // of the session still running in the check's worktree since its turn
            // closed, carried or not, runs alongside it as a command of its turn
            // would (`engram_carried_running_key_for_execution`).
            let starts_declared = declared.is_some();
            let others_running = target.as_ref().and_then(|(_, _, target)| {
                let root = engram_path_key(&target.root);
                record
                    .engram
                    .running_command_keys
                    .keys()
                    .find(|running| {
                        running.as_str() != key
                            && engram_running_command_may_write_in(
                                record,
                                running,
                                &root,
                                starts_declared,
                            )
                    })
                    .cloned()
                    .or_else(|| {
                        engram_carried_running_key_for_execution(
                            &record.engram,
                            current_runtime.as_ref(),
                            &root,
                            key,
                            Some(&starting_execution_id),
                        )
                    })
            });
            let fresh = record
                .engram
                .running_command_keys
                .insert(key.to_owned(), reported)
                .is_none();
            // A new command, even one reusing an earlier command's key, may write
            // under every check whose evidence interval overlapped its observed
            // start (`overlaps_started_at`). A repeated start (ACP's pending, then
            // in progress) may give where it runs only now: it marks what that
            // place reaches using its preserved first-start tick, but never the
            // check the same invocation itself runs.
            engram_mark_own_checks_for_command(
                record,
                key,
                &worktrees,
                reads_only,
                !fresh,
                command_started_at,
                "started",
            );
            if fresh {
                record.engram.withheld_command_keys.remove(key);
                record.engram.uncredited_command_notice_keys.remove(key);
                record.engram.finish_uncredited_command_notice_owner(key);
                record.engram.pending_detached_launcher_notices.remove(key);
            }
            let engram = &mut record.engram;
            // Reset belongs to a genuinely new command. Keep its notice marker
            // afterward so repeated starts/descriptions cannot re-announce it.
            // Placement feedback never withholds later admission: a runtime may
            // report the valid directory on a later start of the same command.
            let argument_refusal = withheld_line.and_then(EngramUncreditedLine::into_arguments);
            if mediated
                && diagnostics_enabled
                && record.runtime.runtime_token() == runtime
                && record.active_turn_generation == turn_generation
                && record.session.workdir == workdir
            {
                engram_apply_uncredited_command_notice(
                    engram,
                    key,
                    ran,
                    dialect,
                    !fresh && cwd.is_some(),
                    argument_refusal,
                    unsupported_focused,
                );
            }
            let started = engram
                .active_turn_checks
                .iter()
                .position(|check| check.key == key && check.end.is_none());
            if let Some((read, bound, shared)) = other_claim_notice
                && !read.roots.is_empty()
                && read.is_current(&inner, index)
            {
                // Capture the order after this frame's own feedback. A later
                // read or published refusal supersedes this optional result.
                let engram = &mut inner.sessions[index].engram;
                engram.uncredited_feedback_revision =
                    engram.uncredited_feedback_revision.wrapping_add(1);
                read.schedule(self, bound, shared, engram.uncredited_feedback_revision);
            }
            let record = &mut inner.sessions[index];
            let engram = &mut record.engram;
            match started {
                Some(position) => {
                    let check = &engram.active_turn_checks[position];
                    if target.as_ref().is_some_and(|(workdir, command, target)| {
                        *workdir == record.session.workdir
                            && *command == check.command
                            && *target == check.target
                    }) {
                        return allow_test_run;
                    }
                    // It names another test or another place now: the check it
                    // started no longer says what ran where, and no new one can
                    // for the rest of the command, since it would begin its
                    // record after writes the old one saw.
                    let sequence = check.sequence;
                    engram_retire_changed_check(record, key, sequence);
                    record.engram.withheld_command_keys.insert(key.to_owned());
                    return allow_test_run;
                }
                // A repeated start that names no test adds nothing.
                None if !fresh && recognised.is_none() && declared.is_none() => {
                    return allow_test_run;
                }
                None if engram.withheld_command_keys.contains(key) => return allow_test_run,
                None => {}
            }
            // A test named only by a later start of its command (an ACP title,
            // then an update) began before its first snapshot: whatever was
            // written in between may be in what it ran, so its outcome is
            // unknown.
            let named_late = !fresh;
            let Some((workdir, command, target)) = target else {
                return allow_test_run;
            };
            if record.session.workdir != workdir {
                // The session moved while the target was resolved.
                return allow_test_run;
            }
            // While the session's capture workers are at their limit, a new test
            // starts no check: its snapshots would add to work that has not
            // finished, whether or not the checks it serves are still kept.
            let workers = record.engram.capture_workers.clone();
            if workers.load(std::sync::atomic::Ordering::SeqCst) >= ENGRAM_CAPTURE_WORKER_LIMIT {
                if record.engram.withheld_command_keys.insert(key.to_owned()) {
                    record
                        .engram
                        .uncredited_command_notice_keys
                        .insert(key.to_owned());
                    engram_publish_check_notice(
                        session_id,
                        &mut record.engram,
                        engram_unrecorded_check_line(
                            &command,
                            "capture capacity reached: earlier capture workers are still running; \
                         wait for them to finish, then run the check again",
                        ),
                        &mut std::io::stderr(),
                    );
                }
                return allow_test_run;
            }
            // Only the latest checks are reported, so a finished check past the
            // limit is dropped now rather than kept, with its snapshots, until
            // the checkpoint drops it. While every kept check still runs, a new
            // test starts none: each would take snapshots no report can hold.
            if record.engram.active_turn_checks.len() >= ENGRAM_TURN_CHECK_LIMIT {
                let Some(oldest) = record
                    .engram
                    .active_turn_checks
                    .iter()
                    .position(|check| check.end.is_some())
                else {
                    if record.engram.withheld_command_keys.insert(key.to_owned()) {
                        record
                            .engram
                            .uncredited_command_notice_keys
                            .insert(key.to_owned());
                        engram_publish_check_notice(
                            session_id,
                            &mut record.engram,
                            engram_unrecorded_check_line(
                                &command,
                                "capture capacity reached: the retained-check limit is occupied by \
                             unfinished checks; wait for them to finish, then run the check again",
                            ),
                            &mut std::io::stderr(),
                        );
                    }
                    return allow_test_run;
                };
                record.engram.active_turn_checks.remove(oldest);
            }
            let start_basis = engram_spawn_basis_capture(
                target.basis_place(),
                &workers,
                provenance,
                &self.capture_lifetime,
                self.clone(),
                session_id.to_owned(),
            );
            // The toolchain is named as the check starts, from the overrides it
            // ran under, not from whatever they say when the turn closes.
            #[cfg(test)]
            let toolchain_command = engram_build_toolchain_command(&command);
            #[cfg(test)]
            let toolchain = if engram_cargo_toolchain_selector(&toolchain_command).is_some() {
                engram_spawn_toolchain_capture(
                    toolchain_command,
                    target.directory.clone(),
                    &workers,
                    &self.capture_lifetime,
                )
            } else {
                EngramToolchainCapture::settled(None)
            };
            #[cfg(test)]
            let sandbox = record
                .active_codex_sandbox_mode
                .map(|mode| mode.as_cli_value().to_owned());
            let foreign_work = restricted_by.is_some();
            // What overlapped it from its start, told in this order. Restricting
            // Claude work is told as its own cause (`fenced_by_outstanding`).
            let overlap_cause = others_running
                .map(|running| {
                    format!(
                        "{} was still running",
                        engram_session_command_label(&running)
                    )
                })
                .or(other_writer)
                .or_else(|| {
                    named_late
                        .then(|| "its command was named a test only by a later start".to_owned())
                });
            let overlapped = overlap_cause.is_some() || foreign_work;
            let sequence = record.engram.next_turn_check_sequence;
            record.engram.next_turn_check_sequence += 1;
            // A new check under the key of a check closed with outcome Unknown is
            // a new run, even of the same command: its end is its own.
            record
                .engram
                .unended_check_closures
                .retain(|closed| closed.key != key);
            record.engram.active_turn_checks.push(EngramTurnCheck {
                host_turn_ref,
                key: key.to_owned(),
                sequence,
                command,
                declared: declared.map(|(_, _, binding)| Box::new(binding)),
                target,
                #[cfg(test)]
                toolchain,
                started_at: started_at.clone(),
                #[cfg(test)]
                sandbox,
                start_basis,
                overlapped,
                overlap_cause,
                fenced_by_outstanding: restricted_by,
                runtime_output_cut: false,
                end: None,
                ended_at: None,
                keyed_by_line: ran == Some(key),
            });
            allow_test_run
        })();
        if admitted_for_test_runs {
            if ran.is_none() {
                self.remember_unclassified_test_command(
                    test_run_origin,
                    workdir,
                    started_at,
                    places,
                    write_places.possible_directories(),
                );
            } else {
                let applied_original_start =
                    self.observe_test_command_description(session_id, provenance, key, ran, cwd);
                if applied_original_start == TestCommandOriginalStart::None
                    && let Some((command, observed_root, declared_binding)) =
                        prepared_test_run_start
                {
                    self.observe_test_command_start(
                        test_run_origin,
                        &command,
                        &observed_root,
                        &started_at,
                        declared_binding.as_ref(),
                    );
                }
            }
        }
        Ok(())
    }

    /// The runtime of `session_id` said again what the running command `key`
    /// runs (`ran`) or where (`cwd`), without starting or ending it (an ACP
    /// update without a status, or the one that ends it). A `cd` the command
    /// line makes counts for the runtime's shell as at a start
    /// (`engram_note_shell_move`), whether or not a check is running. The
    /// key's directory is remembered, and a check it started stands only
    /// while it still names the same test in the same place. Nothing starts
    /// here: a check needs its first snapshot from before its test runs.
    /// Treats `key` as a provider-supplied explicit ID (`Some(key)`); terminal
    /// or ID-less callers must use `note_engram_command_described_with_flush`
    /// with `explicit_id: None`.
    pub(crate) fn note_engram_command_described(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        ran: Option<&str>,
        cwd: Option<&str>,
    ) {
        self.note_engram_command_described_with_flush(
            session_id,
            provenance,
            None,
            None,
            key,
            Some(key),
            false,
            ran,
            cwd,
            || Ok(()),
        )
        .expect("a description without a transcript update cannot fail");
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn note_engram_command_described_with_flush(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        reported_start_provenance: Option<&EngramObservationProvenance>,
        producing_runtime: Option<&RuntimeToken>,
        key: &str,
        explicit_id: Option<&str>,
        reported_command_conflicted: bool,
        ran: Option<&str>,
        cwd: Option<&str>,
        flush: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let dialect = match provenance {
            EngramObservationProvenance::Claude(_) => EngramShellDialect::Bash,
            EngramObservationProvenance::Ambient | EngramObservationProvenance::Runtime { .. } => {
                EngramShellDialect::Unknown
            }
        };
        let described_command = ran.and_then(|line| engram_check_command_in(line, dialect));
        let focused_launch = described_command
            .is_none()
            .then(|| ran.and_then(|line| engram_observed_focused_launch(line, provenance)))
            .flatten();
        let verified_explicit_id = explicit_command_id(key, explicit_id);
        let live_partial_continuation = live_partial_continuation_frame(ran, cwd);
        let (
            location_origin,
            location_workdir,
            pre_description_target,
            pre_reinstatement_target,
            pre_retained_write_target,
            pre_independent_late_write_target,
            pre_live_continuation_target,
            require_acp_reinstatement_match,
            mut provisional_launcher_guard,
        ) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                drop(inner);
                return flush();
            };
            let origin = TestRunCommandOrigin::capture(&inner, index, provenance, key);
            let record = &inner.sessions[index];
            let still_live_in_worktrees = record
                .engram
                .running_command_worktrees
                .iter()
                .any(|(running, _)| running == key);
            let resolved_attribution = ReportedStartAttribution::resolve(
                record,
                provenance,
                reported_start_provenance,
                producing_runtime,
            );
            let pre_target = (!reported_command_conflicted)
                .then_some(verified_explicit_id)
                .flatten()
                .filter(|_| ran.is_some_and(|cmd| !cmd.trim().is_empty()))
                .and_then(|explicit_id| {
                    let attribution = resolved_attribution.as_ref()?;
                    inner
                        .engram_reported_command_starts
                        .has_open_continuation_start(
                            session_id,
                            attribution.provider,
                            attribution.runtime.as_ref(),
                            explicit_id,
                            attribution.turn_generation,
                            attribution.completion_turn_generation,
                            still_live_in_worktrees,
                        )
                        .then(|| attribution.clone())
                });
            // Independent of optional command refinement (e.g. `cwd`-only
            // updates or terminal descriptions that intentionally pass
            // `explicit_id: None` to prevent terminal self-attestation), a
            // bound session whose `running_command_keys` still holds `key` may
            // re-insert `key` into `running_command_worktrees` below. Capture
            // proof of pre-existing `Open + WorktreeEvicted` ownership before
            // the flush so re-placement neither strips live ownership nor
            // leaves a matching terminal unable to settle the entry.
            let pre_reinstatement = (!reported_command_conflicted
                && !still_live_in_worktrees
                && !key.trim().is_empty()
                && record.engram.running_command_keys.contains_key(key))
            .then(|| {
                let attribution = resolved_attribution.as_ref()?;
                inner
                    .engram_reported_command_starts
                    .has_open_continuation_start(
                        session_id,
                        attribution.provider,
                        attribution.runtime.as_ref(),
                        key,
                        attribution.turn_generation,
                        attribution.completion_turn_generation,
                        false,
                    )
                    .then(|| attribution.clone())
            })
            .flatten();
            let pre_retained_write = (!key.trim().is_empty())
                .then(|| {
                    let attribution = resolved_attribution.as_ref()?;
                    inner
                        .engram_reported_command_starts
                        .has_unsettled_entry(
                            session_id,
                            attribution.provider,
                            attribution.runtime.as_ref(),
                            key,
                        )
                        .then(|| attribution.clone())
                })
                .flatten();
            let pre_independent_late_write = (!key.trim().is_empty())
                .then(|| {
                    let attribution = resolved_attribution.as_ref()?;
                    inner
                        .engram_reported_command_starts
                        .has_entry_or_evicted_history(
                            session_id,
                            attribution.provider,
                            attribution.runtime.as_ref(),
                            key,
                        )
                        .then(|| attribution.clone())
                })
                .flatten();
            let require_acp_reinstatement_match = pre_reinstatement
                .as_ref()
                .is_some_and(|attr| attr.provider.acp_runtime().is_some())
                .then_some(ran);
            let pre_live_continuation_target = (!reported_command_conflicted
                && (live_partial_continuation || pre_reinstatement.is_some()))
            .then(|| {
                capture_live_continuation_target(
                    &inner,
                    index,
                    session_id,
                    key,
                    resolved_attribution.as_ref(),
                    require_acp_reinstatement_match,
                )
            })
            .flatten();
            let is_acp_description_pre = resolved_attribution
                .as_ref()
                .is_some_and(|attr| attr.provider.acp_runtime().is_some());
            let can_describe_pre_launcher = !reported_command_conflicted
                && (!is_acp_description_pre
                    || (((still_live_in_worktrees && pre_target.is_some())
                        || (!still_live_in_worktrees
                            && (pre_live_continuation_target
                                .as_ref()
                                .is_some_and(|target| target.was_worktree_evicted)
                                || pre_target.is_some())))
                        && resolved_attribution.as_ref().is_some_and(|attr| {
                            inner
                                .engram_reported_command_starts
                                .live_entry_allows_placement_update(
                                    session_id,
                                    attr.provider,
                                    attr.runtime.as_ref(),
                                    key,
                                    attr.turn_generation,
                                    attr.completion_turn_generation,
                                    still_live_in_worktrees,
                                    ran,
                                )
                        })));
            let (_matched_pre_launcher, provisional_launcher_guard) = if can_describe_pre_launcher
                && let Some(command) = described_command
                    .as_ref()
                    .filter(|cmd| EngramHost::launcher_arguments(cmd).is_some())
                    .or(focused_launch.as_ref())
            {
                origin.describe_deferred_launcher_provisional(&inner, provenance, command)
            } else {
                (false, None)
            };
            (
                origin,
                inner.sessions[index].session.workdir.clone(),
                pre_target,
                pre_reinstatement,
                pre_retained_write,
                pre_independent_late_write,
                pre_live_continuation_target,
                require_acp_reinstatement_match,
                provisional_launcher_guard,
            )
        };
        flush()?;
        #[cfg(test)]
        if let Some(post) = crate::test_run::TEST_BEFORE_LATE_COMMAND_TARGET.take() {
            post();
        }
        // Read the original placeholder before the ordinary description
        // owner consumes it. A description alone cannot invent a start.
        let launch_location = self.observed_full_launch_location(
            &location_origin,
            described_command.as_ref(),
            cwd,
            None,
        );
        if ran.is_none() && cwd.is_none() {
            return Ok(());
        }
        let shell_move = match (cwd, ran) {
            (None, Some(ran)) => engram_shell_move(ran),
            _ => EngramShellMove::Stays,
        };
        // The check the key started, where its shell is and where the command
        // may run, read under a brief lock, so what the description names can
        // be resolved on the file system off it.
        let (
            runtime,
            turn_generation,
            feedback,
            prior_detached_notice,
            position,
            running,
            late_retained_input,
            live_reinstatement_input,
            independent_late_input,
            live_continuation_at_snapshot,
            started,
        ) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return Ok(());
            };
            let record = &inner.sessions[index];
            let engram = &record.engram;
            let live_in_worktrees_now = engram
                .running_command_worktrees
                .iter()
                .any(|(running, _)| running == key);
            let live_running = (engram.running_command_keys.contains_key(key)
                || live_in_worktrees_now)
                .then(|| {
                    (
                        record.session.workdir.clone(),
                        engram_command_write_places(record, key, cwd),
                    )
                });
            let cur_attr = ReportedStartAttribution::resolve(
                record,
                provenance,
                reported_start_provenance,
                producing_runtime,
            );
            let snapshot_runtime = record.runtime.runtime_token();
            let snapshot_turn_generation = record.active_turn_generation;
            let live_continuation_at_snapshot = live_running.is_some()
                && pre_live_continuation_target.as_ref().is_some_and(|target| {
                    confirm_live_continuation_target(
                        &inner,
                        index,
                        session_id,
                        key,
                        target,
                        cur_attr.as_ref(),
                        live_in_worktrees_now,
                        require_acp_reinstatement_match,
                    )
                });
            // Snapshot retained-start late placement unconditionally (even when
            // `live_running` is still `Some`) so if a concurrent turn rollover
            // drops the live key before the final lock, the retained branch
            // uses the execution's own start/late inputs rather than a live
            // shell snapshot that may include an unrelated command's `cd`.
            let late_retained_context = if let Some(pre_attr) = pre_retained_write_target.as_ref()
                && let Some(cur_attr) = cur_attr.as_ref()
                && cur_attr.provider == pre_attr.provider
                && cur_attr.runtime == pre_attr.runtime
            {
                inner
                    .engram_reported_command_starts
                    .unsettled_late_placement_context(
                        session_id,
                        cur_attr.provider,
                        cur_attr.runtime.as_ref(),
                        key,
                    )
            } else {
                None
            };
            let live_reinstatement_input = if live_continuation_at_snapshot
                && !live_in_worktrees_now
                && pre_live_continuation_target
                    .as_ref()
                    .is_some_and(|target| target.was_worktree_evicted)
            {
                late_retained_context.as_ref().map(|context| {
                    context
                        .clone()
                        .reinstatement_placement_input(cwd, ran, &record.session.workdir)
                })
            } else {
                None
            };
            let late_retained_input = late_retained_context.and_then(|context| {
                context.late_placement_input(cwd, ran, &record.session.workdir)
            });
            // When a non-live description/terminal contradicts the unsettled
            // original (or the entry ceased to match), resolve its own
            // reported location independently via `engram_command_worktrees`
            // (covering explicit `cwd`, shell moves, and absolute launcher
            // scripts) without mutating or enriching the unsettled original.
            let has_explicit_late_cwd = cwd.is_some_and(|dir| !dir.trim().is_empty());
            let has_late_shell_move = !matches!(shell_move, EngramShellMove::Stays);
            let independent_late_input = (pre_independent_late_write_target.is_some()
                && (has_explicit_late_cwd
                    || has_late_shell_move
                    || ran.is_some_and(|cmd| !cmd.trim().is_empty())))
            .then(|| {
                (
                    record.session.workdir.clone(),
                    EngramCommandPlaces::at(vec![
                        cwd.filter(|dir| !dir.trim().is_empty()).map(str::to_owned),
                    ]),
                    has_explicit_late_cwd || has_late_shell_move,
                )
            });
            (
                snapshot_runtime,
                snapshot_turn_generation,
                (engram.work_binding.is_some()
                    && runtime_observation_check_owner(record).is_some()
                    && engram.running_command_keys.contains_key(key))
                .then(|| {
                    (
                        record.session.agent,
                        record.session.workdir.clone(),
                        engram_command_directories(record, key, cwd),
                        engram
                            .observed_source_root()
                            .map(|root| (PathBuf::from(&root.root), root.common_dir_key.clone())),
                        Self::engram_session_has_child_binding_shape_locked(&inner, session_id),
                        cwd.is_some()
                            || engram
                                .running_command_keys
                                .get(key)
                                .is_some_and(Option::is_some),
                    )
                }),
                engram.pending_detached_launcher_notices.get(key).cloned(),
                engram_shell_position(record, key),
                live_running,
                late_retained_input,
                live_reinstatement_input,
                independent_late_input,
                live_continuation_at_snapshot,
                engram
                    .running_command_keys
                    .contains_key(key)
                    .then(|| {
                        engram
                            .active_turn_checks
                            .iter()
                            .find(|check| check.key == key && check.end.is_none())
                            .map(|check| {
                                (
                                    check.sequence,
                                    check.command.clone(),
                                    check.declared.is_some(),
                                    check.target.clone(),
                                    record.session.workdir.clone(),
                                    engram_command_directories(record, key, cwd),
                                    engram.observed_source_root().map(|turn_root| {
                                        (
                                            PathBuf::from(&turn_root.root),
                                            turn_root.common_dir_key.clone(),
                                        )
                                    }),
                                )
                            })
                    })
                    .flatten(),
            )
        };
        let moving_to = match &shell_move {
            EngramShellMove::To(to) => engram_resolve_shell_move(position.as_deref(), to),
            _ => None,
        };
        let loss = engram_line_lost_move(&shell_move, ran, position.is_some());
        // Where the running command may write now, as it is described.
        let worktrees = running.map(|(workdir, places)| {
            engram_command_worktrees(&workdir, &places, ran, loss.as_ref())
        });
        let late_retained_worktrees = late_retained_input.map(resolve_late_retained_worktrees);
        let live_reinstatement_restored_unplaced = live_reinstatement_input
            .as_ref()
            .is_some_and(|input| input.restored_unplaced);
        let live_reinstatement_overflowed = live_reinstatement_input
            .as_ref()
            .is_some_and(|input| input.overflowed);
        let live_reinstatement_worktrees =
            live_reinstatement_input.map(resolve_late_retained_worktrees);
        let independent_late_worktrees =
            independent_late_input.and_then(|(workdir, places, include_session_workdir)| {
                let mut resolved = engram_command_worktrees(&workdir, &places, ran, None);
                if !include_session_workdir {
                    // Without explicit `cwd` or shell move, keep only extra
                    // roots discovered by `engram_command_worktrees` (such as
                    // an absolute launcher script or wrapper target directory)
                    // so a plain contradictory command keeps pure
                    // `UnreportedCommand` protection on the writer's workdir
                    // while external launcher roots are fenced independently.
                    let workdir_root = engram_worktree_root(FsPath::new(&workdir));
                    resolved.retain(|wt| wt.as_deref() != Some(workdir_root.as_str()));
                }
                (!resolved.is_empty()).then_some(resolved)
            });
        let stands = started.as_ref().map(
            |(_, command, declared, target, workdir, directories, credit_root)| {
                // A declared check is named again by the declared route, the
                // way it was recognised (`engram_declared_candidate`); it
                // keeps the binding its start made.
                let named = match ran {
                    Some(ran) if *declared => {
                        engram_declared_candidate(ran).map(|(named, _)| named)
                    }
                    Some(ran) => engram_check_command_like(ran, command),
                    None => Some(command.clone()),
                };
                named.is_some_and(|named| {
                    named == *command
                        && engram_check_worktree_from(
                            &named,
                            FsPath::new(workdir),
                            directories.as_deref(),
                            credit_root.as_ref().map(|(root, common_dir_key)| {
                                (root.as_path(), common_dir_key.as_str())
                            }),
                        )
                        .is_some_and(|now| now == *target)
                })
            },
        );
        // Descriptions may first reveal a refused test, but cannot start a
        // check: its begin snapshot would be after the command's writes.
        // Admission and remedy classification share the start path's readers,
        // including their filesystem work, entirely outside the state lock.
        let argument_refusal = feedback.as_ref().and_then(
            |(session_agent, workdir, directories, credit_root, child, reports_directory)| {
                let check = ran.and_then(engram_check_command)?;
                let credit = credit_root
                    .as_ref()
                    .map(|(root, common_dir_key)| (root.as_path(), common_dir_key.as_str()));
                if engram_check_worktree_from(
                    &check,
                    FsPath::new(workdir),
                    directories.as_deref(),
                    credit,
                )
                .is_some()
                {
                    return None;
                }
                engram_uncredited_test_line_for_agent(
                    &check,
                    None,
                    workdir,
                    directories.as_deref(),
                    credit,
                    *child,
                    *reports_directory,
                    *session_agent,
                )
                .and_then(EngramUncreditedLine::into_arguments)
            },
        );
        let unsupported_focused = if argument_refusal.is_none() {
            feedback.as_ref().and_then(|(_, workdir, directories, ..)| {
                let effective = ran.map(|ran| (ran, dialect)).or_else(|| {
                    cwd.and_then(|_| {
                        prior_detached_notice
                            .as_ref()
                            .and_then(|(saved_cmd, _, _)| saved_cmd.as_ref())
                            .map(|(saved_ran, saved_dialect)| (saved_ran.as_str(), *saved_dialect))
                    })
                });
                effective.and_then(|(line, line_dialect)| {
                    engram_unsupported_focused_feedback_with(line, line_dialect, || {
                        engram_focused_launcher_kind_for_command(
                            line,
                            FsPath::new(workdir),
                            directories.as_deref(),
                        )
                    })
                })
            })
        } else {
            None
        };
        #[cfg(test)]
        if let Some(before_apply) =
            TEST_BEFORE_DESCRIBE_APPLY_LOCK.with(|slot| slot.borrow_mut().take())
        {
            before_apply();
        }
        let allow_test_run_description = (|| -> bool {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return false;
            };
            let post_attribution = ReportedStartAttribution::resolve(
                &inner.sessions[index],
                provenance,
                reported_start_provenance,
                producing_runtime,
            );
            if !reported_command_conflicted
                && let (Some(pre_attribution), Some(explicit_id), Some(ran)) =
                    (pre_description_target, verified_explicit_id, ran)
            {
                let still_live_in_worktrees = inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(running, _)| running == key);
                if let Some(post_attribution) = post_attribution.as_ref()
                    && *post_attribution == pre_attribution
                {
                    inner.engram_reported_command_starts.note_description(
                        session_id,
                        post_attribution.provider,
                        post_attribution.runtime.clone(),
                        explicit_id,
                        post_attribution.turn_generation,
                        post_attribution.completion_turn_generation,
                        still_live_in_worktrees,
                        ran,
                    );
                }
            }
            let reinstatement_attribution = pre_reinstatement_target.and_then(|pre_attribution| {
                let post_attribution = post_attribution.as_ref()?;
                (*post_attribution == pre_attribution).then(|| post_attribution.clone())
            });
            let late_retained_write_attribution =
                pre_retained_write_target
                    .as_ref()
                    .and_then(|pre_attribution| {
                        let post_attribution = post_attribution.as_ref()?;
                        (post_attribution.provider == pre_attribution.provider
                            && post_attribution.runtime == pre_attribution.runtime)
                            .then(|| post_attribution.clone())
                    });
            let independent_late_write_attribution = pre_independent_late_write_target
                .as_ref()
                .and_then(|pre_attribution| {
                    let post_attribution = post_attribution.as_ref()?;
                    (post_attribution.provider == pre_attribution.provider
                        && post_attribution.runtime == pre_attribution.runtime)
                        .then(|| post_attribution.clone())
                });
            let disposition = claude_observation_disposition(&inner.sessions[index], provenance);
            let diagnostics_enabled = ordinary_runtime_observation_enabled(&inner, session_id);
            let location_current = location_origin.runtime_identity
                == test_run_runtime_identity(&inner.sessions[index], provenance)
                && location_origin.turn_generation == inner.sessions[index].active_turn_generation
                && location_workdir == inner.sessions[index].session.workdir;
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            if disposition != ClaudeObservationDisposition::Current {
                // Attributed to no grant: the live grant is excluded from it. A
                // command it describes started no check, so none is dropped.
                claude_exclude_observation(
                    record,
                    disposition,
                    provenance,
                    &EngramRecorderObservation::CommandDescribed { key, ran, cwd },
                );
            }
            if !reported_command_conflicted
                && disposition == ClaudeObservationDisposition::Current
                && diagnostics_enabled
                && location_current
                && !record
                    .engram
                    .active_turn_checks
                    .iter()
                    .any(|check| check.key == key)
                && let Some((root, original_start)) = launch_location
            {
                engram_note_observed_launch_location(record, &root, &original_start);
            }
            if disposition == ClaudeObservationDisposition::Current
                && diagnostics_enabled
                && record.runtime.runtime_token() == runtime
                && record.active_turn_generation == turn_generation
                && feedback
                    .as_ref()
                    .is_some_and(|(_, workdir, ..)| *workdir == record.session.workdir)
                && record.engram.work_binding.is_some()
                && runtime_observation_check_owner(record).is_some()
                && record.engram.running_command_keys.contains_key(key)
            {
                engram_apply_uncredited_command_notice(
                    &mut record.engram,
                    key,
                    ran,
                    dialect,
                    cwd.is_some(),
                    argument_refusal,
                    unsupported_focused,
                );
            }
            if !reported_command_conflicted
                && let (Some((sequence, _, _, _, workdir, _, _)), Some(stands)) = (started, stands)
                && !(stands && workdir == record.session.workdir)
            {
                // It names another test or another place now: the check no
                // longer says what ran where, and no new one can for the rest
                // of the command.
                engram_retire_changed_check(record, key, sequence);
                record.engram.withheld_command_keys.insert(key.to_owned());
            }
            let live_in_collections = record.engram.running_command_keys.contains_key(key)
                || record
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(running, _)| running == key);
            let allow_test_run_description = if live_in_collections
                && let Some(mut worktrees) = worktrees
            {
                // It may write where it is now said to run, under a check
                // another session has open there (unless it ended meanwhile),
                // under a carried check of its own session, and under another
                // check of its own turn.
                let was_in_worktrees = record
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(running, _)| running == key);
                let current_runtime = record.runtime.runtime_token();
                let current_turn_generation = record.active_turn_generation;
                // A live partial description carries only `cwd` (omitting `ran`, so
                // `engram_command_worktrees` misses command-derived paths like
                // `cd child && ...`) or only `ran` (omitting `cwd`, so an unbound
                // session misses an earlier retained `cwd` absent from
                // `running_command_keys`). When the same open entry, key owner,
                // attached runtime token, and turn generation are still confirmed
                // under this lock, merge precomputed `late_retained_worktrees` into
                // `worktrees` without duplicates so both live overlap fencing and
                // active tracking see the derived and uncertain places; under
                // uncertainty never attribute earlier state to a successor or mark
                // a new place covered.
                let live_placement_update_allowed = !reported_command_conflicted
                    && current_runtime == runtime
                    && current_turn_generation == turn_generation
                    && late_retained_write_attribution
                        .as_ref()
                        .is_some_and(|post_attr| {
                            pre_retained_write_target.as_ref().is_some_and(|pre_attr| {
                                pre_attr.turn_generation == post_attr.turn_generation
                            }) && inner
                                .engram_reported_command_starts
                                .live_entry_allows_placement_update(
                                    session_id,
                                    post_attr.provider,
                                    post_attr.runtime.as_ref(),
                                    key,
                                    post_attr.turn_generation,
                                    post_attr.completion_turn_generation,
                                    was_in_worktrees,
                                    ran,
                                )
                        });
                let existing_live_overflow_wildcard = was_in_worktrees
                    && live_placement_update_allowed
                    && inner.sessions[index]
                        .engram
                        .running_command_worktrees
                        .iter()
                        .any(|(running, wts)| running == key && wts.iter().any(Option::is_none));
                let live_reinstatement_confirmed = !reported_command_conflicted
                    && !was_in_worktrees
                    && reinstatement_attribution.is_some()
                    && live_placement_update_allowed
                    && live_continuation_at_snapshot
                    && live_reinstatement_worktrees.is_some()
                    && pre_live_continuation_target.as_ref().is_some_and(|target| {
                        target.was_worktree_evicted
                            && confirm_live_continuation_target(
                                &inner,
                                index,
                                session_id,
                                key,
                                target,
                                post_attribution.as_ref(),
                                false,
                                require_acp_reinstatement_match,
                            )
                    });
                let live_continuation_identity_confirmed = live_partial_continuation
                    && live_placement_update_allowed
                    && live_continuation_at_snapshot
                    && pre_live_continuation_target.as_ref().is_some_and(|target| {
                        confirm_live_continuation_target(
                            &inner,
                            index,
                            session_id,
                            key,
                            target,
                            post_attribution.as_ref(),
                            was_in_worktrees,
                            require_acp_reinstatement_match,
                        )
                    });
                if live_reinstatement_confirmed
                    && let Some(retained_worktrees) = live_reinstatement_worktrees
                {
                    merge_worktrees_dedup(&mut worktrees, retained_worktrees);
                } else if live_continuation_identity_confirmed
                    && let Some(late_worktrees) = late_retained_worktrees
                {
                    merge_worktrees_dedup(&mut worktrees, late_worktrees);
                }
                let unconfirmed_reported_reinstatement = !was_in_worktrees
                    && !live_reinstatement_confirmed
                    && (reported_command_conflicted
                        || reinstatement_attribution.is_some()
                        || post_attribution.as_ref().is_some_and(|post_attr| {
                            inner
                                .engram_reported_command_starts
                                .has_entry_or_evicted_history(
                                    session_id,
                                    post_attr.provider,
                                    post_attr.runtime.as_ref(),
                                    key,
                                )
                        }));
                let skip_live_slot_mutation =
                    unconfirmed_reported_reinstatement || reported_command_conflicted;
                let is_tracked_acp_key = post_attribution.as_ref().is_some_and(|post_attr| {
                    post_attr.provider.acp_runtime().is_some()
                        && inner
                            .engram_reported_command_starts
                            .has_entry_or_evicted_history(
                                session_id,
                                post_attr.provider,
                                post_attr.runtime.as_ref(),
                                key,
                            )
                });
                let record = &mut inner.sessions[index];
                if !skip_live_slot_mutation
                    && let (Some(cwd), Some(remembered)) =
                        (cwd, record.engram.running_command_keys.get_mut(key))
                {
                    *remembered = Some(cwd.to_owned());
                }
                let (mut worktrees, unplaced) = engram_place_command_worktrees(record, worktrees);
                let reads_only = engram_session_command_reads_only(record, ran);
                let (concrete_worktrees_for_coverage, retention_overflow_wildcard) =
                    apply_retention_overflow_wildcard(
                        &mut worktrees,
                        reads_only,
                        live_reinstatement_confirmed && live_reinstatement_overflowed,
                        existing_live_overflow_wildcard,
                    );
                let command_started_at = if skip_live_slot_mutation {
                    // Never insert or mutate a live slot in `running_command_worktrees`
                    // or promote `WorktreeEvicted` -> `LiveOwner` on a conflicted frame
                    // or when post-flush reinstatement confirmation fails.
                    record.engram.running_command_started_at.get(key).copied()
                } else {
                    let (started_at, evicted_worktree_key) = engram_note_command_worktrees(
                        record,
                        key,
                        if reads_only {
                            Vec::new()
                        } else {
                            worktrees.clone()
                        },
                        None,
                    );
                    if let Some(evicted) = evicted_worktree_key {
                        inner
                            .engram_reported_command_starts
                            .note_worktree_evicted(session_id, &evicted);
                    }
                    if !was_in_worktrees {
                        if let Some(attribution) = reinstatement_attribution {
                            if live_reinstatement_confirmed {
                                inner
                                    .engram_reported_command_starts
                                    .note_worktree_reinstated(
                                        session_id,
                                        attribution.provider,
                                        attribution.runtime,
                                        key,
                                        attribution.turn_generation,
                                        attribution.completion_turn_generation,
                                    );
                            }
                        } else {
                            inner
                                .engram_reported_command_starts
                                .note_unattributed_worktree_start(session_id, key);
                        }
                    }
                    started_at
                };
                // Deliberate fail-closed trade-off: when live owner/generation/command
                // agreement cannot be confirmed after flush (or a live partial
                // continuation / evicted reinstatement is unconfirmed), skip
                // recording placement evidence or protected coverage on the
                // unsettled entry while still fencing this frame's own reported
                // location below.
                if live_placement_update_allowed
                    && !skip_live_slot_mutation
                    && (!live_partial_continuation
                        || live_continuation_identity_confirmed
                        || live_reinstatement_confirmed)
                    && let Some(post_attr) = post_attribution.as_ref()
                {
                    inner
                        .engram_reported_command_starts
                        .record_late_placement_evidence(
                            session_id,
                            post_attr.provider,
                            post_attr.runtime.as_ref(),
                            key,
                            ran,
                            cwd,
                        );
                    if !reads_only {
                        inner
                            .engram_reported_command_starts
                            .record_protected_write_worktrees(
                                session_id,
                                post_attr.provider,
                                post_attr.runtime.as_ref(),
                                key,
                                &concrete_worktrees_for_coverage,
                                unplaced,
                                cwd,
                            );
                    }
                }
                let record = &mut inner.sessions[index];
                engram_fence_carried_for_own_command(
                    record,
                    &worktrees,
                    ran,
                    unplaced
                        || retention_overflow_wildcard
                        || (live_reinstatement_confirmed && live_reinstatement_restored_unplaced),
                );
                engram_mark_own_checks_for_command(
                    record,
                    key,
                    &worktrees,
                    reads_only,
                    true,
                    command_started_at,
                    "runs there",
                );
                let placed = !reads_only && record.claude_outstanding.holds(key);
                if placed {
                    record.claude_outstanding.place(key, &worktrees);
                    engram_reconcile_claude_work(&mut inner, index, &[key.to_owned()]);
                }
                engram_mark_checks_overlapped_by(
                    &mut inner,
                    index,
                    EngramWriterAct::Command {
                        worktrees: &worktrees,
                        ran,
                        unplaced: unplaced || retention_overflow_wildcard,
                    },
                );
                !skip_live_slot_mutation && (!is_tracked_acp_key || live_placement_update_allowed)
            } else if !live_in_collections
                && (late_retained_write_attribution.is_some()
                    || independent_late_write_attribution.is_some())
            {
                // Confirm command agreement with the unsettled original BEFORE
                // mutating any placement or coverage state on it. A contradictory
                // terminal, Ambiguous/Settled key, or post-contradiction sparse
                // follow-up must fence its own reported location independently
                // without consuming, enriching, or marking that location covered
                // on the original entry.
                let matches_unsettled = late_retained_write_attribution
                    .as_ref()
                    .filter(|_| !reported_command_conflicted)
                    .and_then(|post_attr| {
                        inner
                            .engram_reported_command_starts
                            .unsettled_entry_matches_command(
                                session_id,
                                post_attr.provider,
                                post_attr.runtime.as_ref(),
                                key,
                                ran,
                                post_attr.completion_turn_generation,
                            )
                    });
                if matches_unsettled == Some(true)
                    && let Some(post_attr) = late_retained_write_attribution.as_ref()
                {
                    // Retain any matching post-live-key command text and explicit
                    // `cwd` purely as placement evidence (never mutating `command`
                    // identity) so a subsequent split `cwd`-only or command-only
                    // frame still resolves command-derived paths.
                    inner
                        .engram_reported_command_starts
                        .record_late_placement_evidence(
                            session_id,
                            post_attr.provider,
                            post_attr.runtime.as_ref(),
                            key,
                            ran,
                            cwd,
                        );
                    // After live-key loss, a late description or terminal naming a
                    // write location not already covered by this execution's
                    // earlier placement must still fence carried checks there
                    // before `command_finished` suppresses `UnreportedCommand` via
                    // `Presence`. Use only `late_retained_worktrees` (never the
                    // live `worktrees` snapshot) so a concurrent rollover never
                    // feeds an unrelated shell move into the retained branch.
                    if let Some(late_worktrees) = late_retained_worktrees {
                        let record = &inner.sessions[index];
                        let (placed_worktrees, unplaced) =
                            engram_place_command_worktrees(record, late_worktrees);
                        let reads_only = engram_session_command_reads_only(record, ran);
                        if !reads_only
                            && let Some((uncovered_worktrees, uncovered_unplaced)) = inner
                                .engram_reported_command_starts
                                .uncovered_write_worktrees(
                                    session_id,
                                    post_attr.provider,
                                    post_attr.runtime.as_ref(),
                                    key,
                                    &placed_worktrees,
                                    unplaced,
                                )
                            && (!uncovered_worktrees.is_empty() || uncovered_unplaced)
                        {
                            let fence_worktrees = if uncovered_unplaced {
                                placed_worktrees.as_slice()
                            } else {
                                uncovered_worktrees.as_slice()
                            };
                            let record = &mut inner.sessions[index];
                            engram_fence_carried_for_own_command(
                                record,
                                fence_worktrees,
                                ran,
                                uncovered_unplaced,
                            );
                            engram_mark_checks_overlapped_by(
                                &mut inner,
                                index,
                                EngramWriterAct::Command {
                                    worktrees: fence_worktrees,
                                    ran,
                                    unplaced: uncovered_unplaced,
                                },
                            );
                            inner
                                .engram_reported_command_starts
                                .record_protected_write_worktrees(
                                    session_id,
                                    post_attr.provider,
                                    post_attr.runtime.as_ref(),
                                    key,
                                    &placed_worktrees,
                                    unplaced,
                                    cwd,
                                );
                        }
                    }
                    true
                } else {
                    if let Some(contra_worktrees) = independent_late_worktrees {
                        let record = &inner.sessions[index];
                        let (placed_worktrees, unplaced) =
                            engram_place_command_worktrees(record, contra_worktrees);
                        let reads_only = engram_session_command_reads_only(record, ran);
                        if !reads_only {
                            let record = &mut inner.sessions[index];
                            engram_fence_carried_for_own_command(
                                record,
                                &placed_worktrees,
                                ran,
                                unplaced,
                            );
                            engram_mark_checks_overlapped_by(
                                &mut inner,
                                index,
                                EngramWriterAct::Command {
                                    worktrees: &placed_worktrees,
                                    ran,
                                    unplaced,
                                },
                            );
                        }
                    }
                    false
                }
            } else {
                !reported_command_conflicted
            };
            // A replaced runtime's shell is not the session's. A refused or
            // conflicted description must not overwrite an existing pending
            // shell move of `key`.
            if disposition != ClaudeObservationDisposition::Replaced {
                let record = &mut inner.sessions[index];
                if allow_test_run_description {
                    engram_note_shell_move(
                        record,
                        key,
                        &runtime,
                        shell_move,
                        (position.as_deref(), moving_to),
                        loss,
                    );
                } else {
                    engram_note_refused_shell_move(record, &runtime, shell_move, moving_to, loss);
                }
            }
            if allow_test_run_description
                && let Some(command) = described_command
                    .as_ref()
                    .filter(|cmd| EngramHost::launcher_arguments(cmd).is_some())
                    .or(focused_launch.as_ref())
            {
                location_origin.commit_deferred_launcher_plan(
                    &inner,
                    provenance,
                    command,
                    &mut provisional_launcher_guard,
                );
            }
            drop(provisional_launcher_guard.take());
            allow_test_run_description
        })();
        if allow_test_run_description {
            self.observe_test_command_description(session_id, provenance, key, ran, cwd);
        }
        Ok(())
    }

    /// A declared test's artifact verdict is its run's outcome in the Test
    /// Runs list, as the declared-artifact adapter owns that verdict
    /// (docs/features/test-runs.md). It applies only to the one row this
    /// exit itself ended (`ended`, from `observe_test_command_end`): with
    /// none or several, or once that row is gone, the native state stands.
    /// A failure may override a native exit 0, and the native exit code
    /// stays beside it; an unreadable or mismatched result is unknown.
    pub(crate) fn apply_declared_verdict_to_test_run(
        &self,
        ended: &[String],
        outcome: Option<EngramExecutionOutcome>,
    ) {
        self.apply_declared_verdict_to_test_run_with_detail(ended, outcome, None);
    }

    pub(crate) fn apply_declared_verdict_to_test_run_with_detail(
        &self,
        ended: &[String],
        outcome: Option<EngramExecutionOutcome>,
        unknown_detail: Option<&str>,
    ) {
        let [id] = ended else {
            return;
        };
        let state = match outcome {
            Some(EngramExecutionOutcome::Succeeded) => TestRunState::Passed,
            Some(EngramExecutionOutcome::Failed) => TestRunState::Failed,
            _ => TestRunState::Unknown,
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let persist = inner.test_run_observations.update(id, |row| {
            let eligible = row.declared_artifact.is_some()
                && !row.launch_only
                && row.summary.ended_at.is_some()
                && (row.summary.state != state
                    || row.declared_verdict_pending
                    || (state == TestRunState::Unknown
                        && unknown_detail
                            .is_some_and(|detail| row.summary.error.as_deref() != Some(detail))));
            eligible.then(|| {
                row.summary.state = state;
                row.declared_verdict_pending = false;
                if state == TestRunState::Unknown
                    && let Some(detail) = unknown_detail
                {
                    row.summary.error = Some(detail.to_owned());
                }
                row.clone()
            })
        });
        if let Some(Some(observation)) = persist {
            self.persist_test_command_observation_locked(&mut inner, observation);
        }
    }

    /// `command` finished in `session_id`. A running check ends with what the
    /// runtime said about its end, and its closing snapshot is taken on its
    /// own thread. `exit` is `None` from a runtime that says nothing usable.
    /// A background command's result marks its launch: it keeps counting as
    /// running for the rest of the turn, since TermAl never sees it end.
    #[cfg(test)]
    pub(crate) fn note_engram_command_finished(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        command: &str,
        output: &str,
        exit: Option<EngramCommandExit>,
    ) {
        self.note_engram_command_finished_with_capture(
            session_id, provenance, key, command, output, exit, false,
        );
    }

    #[cfg(test)]
    pub(crate) fn note_engram_command_finished_with_capture(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        command: &str,
        output: &str,
        exit: Option<EngramCommandExit>,
        runtime_output_cut: bool,
    ) {
        self.note_engram_command_finished_reported(
            session_id,
            provenance,
            key,
            command,
            Some(command),
            output,
            exit,
            runtime_output_cut,
        );
    }

    /// Preserves an ACP completion's actual command absence independently of
    /// the label shown in its transcript card.
    /// Treats `key` as a provider-supplied explicit ID (`Some(key)`); ID-less
    /// fallback callers must use `note_engram_command_finished_reported_with_id`
    /// with `explicit_id: None`.
    pub(crate) fn note_engram_command_finished_reported(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        command: &str,
        reported_command: Option<&str>,
        output: &str,
        exit: Option<EngramCommandExit>,
        runtime_output_cut: bool,
    ) {
        self.note_engram_command_finished_reported_with_id(
            session_id,
            provenance,
            None,
            None,
            key,
            Some(key),
            command,
            reported_command,
            false,
            output,
            exit,
            runtime_output_cut,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_engram_command_finished_reported_with_id(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        reported_start_provenance: Option<&EngramObservationProvenance>,
        producing_runtime: Option<&RuntimeToken>,
        key: &str,
        explicit_id: Option<&str>,
        command: &str,
        reported_command: Option<&str>,
        reported_command_conflicted: bool,
        output: &str,
        exit: Option<EngramCommandExit>,
        runtime_output_cut: bool,
    ) {
        self.note_engram_command_finished_reported_with_id_and_observation_hook(
            session_id,
            provenance,
            reported_start_provenance,
            producing_runtime,
            key,
            explicit_id,
            command,
            reported_command,
            reported_command_conflicted,
            output,
            exit,
            runtime_output_cut,
            #[cfg(test)]
            || {},
        );
    }

    #[cfg(test)]
    pub(crate) fn note_engram_command_finished_reported_with_observation_hook(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        command: &str,
        reported_command: Option<&str>,
        output: &str,
        exit: Option<EngramCommandExit>,
        runtime_output_cut: bool,
        after_observation_end: impl FnOnce(),
    ) {
        self.note_engram_command_finished_reported_with_id_and_observation_hook(
            session_id,
            provenance,
            None,
            None,
            key,
            Some(key),
            command,
            reported_command,
            false,
            output,
            exit,
            runtime_output_cut,
            after_observation_end,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn note_engram_command_finished_reported_with_id_and_observation_hook(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        reported_start_provenance: Option<&EngramObservationProvenance>,
        producing_runtime: Option<&RuntimeToken>,
        key: &str,
        explicit_id: Option<&str>,
        command: &str,
        reported_command: Option<&str>,
        reported_command_conflicted: bool,
        output: &str,
        exit: Option<EngramCommandExit>,
        runtime_output_cut: bool,
        #[cfg(test)] after_observation_end: impl FnOnce(),
    ) {
        let test_run_finish_policy = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_session_index(session_id) {
                let in_running_worktrees = inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(running, _)| running == key);
                if reported_command_conflicted {
                    if in_running_worktrees {
                        TestRunFinishPolicy::ConflictedUnknownOnly
                    } else {
                        TestRunFinishPolicy::Skip
                    }
                } else if let Some(attribution) = ReportedStartAttribution::resolve(
                    &inner.sessions[index],
                    provenance,
                    reported_start_provenance,
                    producing_runtime,
                ) && attribution.provider.acp_runtime().is_some()
                    && let Some(explicit_id) = explicit_command_id(key, explicit_id)
                    && !inner
                        .engram_reported_command_starts
                        .can_attribute_test_run_finish(
                            session_id,
                            attribution.provider,
                            attribution.runtime.as_ref(),
                            explicit_id,
                            reported_command,
                            attribution.completion_turn_generation,
                            in_running_worktrees,
                        )
                {
                    TestRunFinishPolicy::Skip
                } else {
                    TestRunFinishPolicy::Normal
                }
            } else {
                TestRunFinishPolicy::Normal
            }
        };
        let effective_exit = match test_run_finish_policy {
            TestRunFinishPolicy::Normal => exit,
            TestRunFinishPolicy::ConflictedUnknownOnly | TestRunFinishPolicy::Skip => {
                if exit == Some(EngramCommandExit::NotFinished) {
                    exit
                } else {
                    Some(EngramCommandExit::Unknown)
                }
            }
        };
        if test_run_finish_policy == TestRunFinishPolicy::Normal {
            self.observe_test_command_description(
                session_id,
                provenance,
                key,
                reported_command,
                None,
            );
        }
        // Keep the original declared owner across END and its artifact read.
        // Only this captured owner can owe a later verdict application.
        let (observed_declared, launcher_outputs) = match test_run_finish_policy {
            TestRunFinishPolicy::Skip => (None, Vec::new()),
            TestRunFinishPolicy::Normal | TestRunFinishPolicy::ConflictedUnknownOnly => {
                let inner = self.inner.lock().expect("state mutex poisoned");
                let index = inner.find_session_index(session_id);
                let outputs = index
                    .filter(|_| exit != Some(EngramCommandExit::NotFinished))
                    .map(|i| Self::pending_launcher_outputs_locked(&inner, i, provenance, key))
                    .unwrap_or_default();
                let declared = (test_run_finish_policy == TestRunFinishPolicy::Normal)
                    .then(|| {
                        index.and_then(|index| {
                            runtime_unadmitted_trace(&inner.sessions[index], provenance).and_then(
                                |trace| {
                                    let entry = trace
                                        .commands
                                        .iter()
                                        .rev()
                                        .find(|entry| entry.tool_key == key)?;
                                    entry.declared.clone().map(|binding| {
                                        (
                                            trace.host_turn_ref.clone(),
                                            entry.check.host_check_id.clone(),
                                            binding,
                                        )
                                    })
                                },
                            )
                        })
                    })
                    .flatten();
                (declared, outputs)
            }
        };
        // Record the provider boundary before artifact capture can retain a
        // terminal result. Only this boundary may finalize native host proof.
        // The rows this exit ended, exactly: a declared verdict below applies
        // only to one of them, never to a row an earlier end closed.
        let ended_test_runs = match test_run_finish_policy {
            TestRunFinishPolicy::Skip => Vec::new(),
            TestRunFinishPolicy::ConflictedUnknownOnly => {
                let ended = self.observe_test_command_end(
                    session_id,
                    provenance,
                    key,
                    Some(EngramCommandExit::Unknown),
                );
                self.finish_launcher_outputs(session_id, launcher_outputs);
                ended
            }
            TestRunFinishPolicy::Normal => {
                let ended = if observed_declared.is_some() {
                    self.observe_test_command_end_awaiting_declared_verdict(
                        session_id, provenance, key, exit,
                    )
                } else if let Some(ended) = self.end_untraced_declared_observation(
                    session_id,
                    provenance,
                    key,
                    reported_command,
                    exit,
                    #[cfg(test)]
                    after_observation_end,
                ) {
                    ended
                } else {
                    self.observe_test_command_end(session_id, provenance, key, exit)
                };
                self.observe_test_command_artifact(
                    session_id,
                    provenance,
                    key,
                    command,
                    output,
                    runtime_output_cut,
                );
                self.finish_launcher_outputs(session_id, launcher_outputs);
                ended
            }
        };
        // A test's output can be long, so its result lines are read before
        // the lock is taken, for the test the runtime says finished, and only
        // when a check of the command is running: most commands have none.
        let (
            starting_check,
            workdir,
            unresolved_writers,
            launch_held_target,
            observed_launcher,
            observed_completion,
        ) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let (
                starting_check,
                workdir,
                launch_held_target,
                observed_launcher,
                observed_completion,
            ) = {
                let record = &inner.sessions[index];
                let starting_check = record
                    .engram
                    .active_turn_checks
                    .iter()
                    .find(|check| check.key == key && check.end.is_none())
                    .cloned();
                // A launcher full gate with batch members reads the session's
                // held claims at its launch, off the lock below, so each member
                // carries the fence its claim has then (`batch_binds.rs`).
                // Only for a launch that is carried: a foreground gate, or a
                // dropped launch, binds no member.
                let launch_held_target = starting_check
                    .as_ref()
                    .filter(|check| {
                        engram_launch_needs_held_read(
                            &inner,
                            index,
                            session_id,
                            check,
                            effective_exit,
                        )
                    })
                    .and_then(|_| {
                        Self::engram_binding_target_for_session_shape_locked(
                            &inner, session_id, true,
                        )
                        .ok()
                        .flatten()
                    });
                (
                    starting_check.clone(),
                    record.session.workdir.clone(),
                    launch_held_target,
                    (test_run_finish_policy == TestRunFinishPolicy::Normal)
                        .then(|| {
                            runtime_unadmitted_trace(record, provenance).and_then(|trace| {
                                let entry = trace
                                    .commands
                                    .iter()
                                    .rev()
                                    .find(|entry| entry.tool_key == key)?;
                                let command = entry.recognized_command.as_ref()?;
                                (entry.declared.is_none()
                                    && !entry.launch_only
                                    && command.kind == EngramVerificationKind::Test
                                    && !runtime_observed_command_needs_completion(command)
                                    && engram_launcher_words(command).is_some())
                                .then(|| {
                                    (
                                        trace.host_turn_ref.clone(),
                                        entry.check.host_check_id.clone(),
                                        starting_check
                                            .as_ref()
                                            .is_some_and(|check| check.command == *command),
                                    )
                                })
                            })
                        })
                        .flatten(),
                    (test_run_finish_policy == TestRunFinishPolicy::Normal)
                        .then(|| {
                            runtime_unadmitted_trace(record, provenance).and_then(|trace| {
                                let entry = trace
                                    .commands
                                    .iter()
                                    .rev()
                                    .find(|entry| entry.tool_key == key)?;
                                let command = entry.recognized_command.as_ref()?;
                                (entry.declared.is_none()
                                    && runtime_observed_command_needs_completion(command))
                                .then(|| {
                                    (
                                        trace.host_turn_ref.clone(),
                                        entry.check.host_check_id.clone(),
                                        command.clone(),
                                    )
                                })
                            })
                        })
                        .flatten(),
                )
            };
            // Only an ending check counts the other writers in a turn now.
            let unresolved_writers = if starting_check.is_some() {
                engram_unresolved_writers(&mut inner, index)
            } else {
                Vec::new()
            };
            (
                starting_check,
                workdir,
                unresolved_writers,
                launch_held_target,
                observed_launcher,
                observed_completion,
            )
        };
        // Reuse the declared owner's start binding and artifact verdict,
        // off the state lock. Shell success alone cannot prove a declared
        // test passed; a stale/mismatched completion remains indeterminate.
        let observed_declared = observed_declared.map(|(turn, check_id, binding)| {
            let matches = reported_command
                .and_then(engram_declared_candidate)
                .is_some_and(|(_, words)| {
                    engram_declared_words(&binding.entry.command)
                        .is_ok_and(|expected| expected == words)
                });
            let (outcome, detail) = if matches {
                let exit = exit.unwrap_or(EngramCommandExit::Unknown);
                let result = engram_declared_result(&binding, exit);
                if exit != EngramCommandExit::NotFinished {
                    engram_write_declared_diagnostic(&mut std::io::stderr(), &result);
                }
                let detail = match &result.verdict {
                    EngramTrxVerdict::Unknown(reason) => Some(reason.clone()),
                    _ => None,
                };
                (engram_declared_outcome(exit, &result), detail)
            } else {
                (Some(EngramExecutionOutcome::Unknown), None)
            };
            (turn, check_id, binding, outcome, detail)
        });
        if let Some((_, _, _, outcome, detail)) = &observed_declared {
            self.apply_declared_verdict_to_test_run_with_detail(
                &ended_test_runs,
                *outcome,
                detail.as_deref(),
            );
        }
        // On the recorder's path, so bounded as the turn path's own held read.
        let launch_held = launch_held_target.map(|target| {
            target.adapter.read_held_claims(
                &target.connection,
                target
                    .settings
                    .call_timeout()
                    .min(ENGRAM_WORK_BINDING_COMMAND_TIMEOUT),
            )
        });
        let reading = engram_read_check_end(
            starting_check.as_ref(),
            session_id,
            reported_command,
            output,
            effective_exit,
        );
        // Share only the existing owner's validated completion. A
        // missing diagnostic start cannot be rebuilt from stdout or a title.
        let observed_completion = observed_completion.map(|(turn, check_id, command)| {
            let completion = starting_check
                .as_ref()
                .filter(|check| check.host_turn_ref == turn && check.command == command)
                .and_then(|_| {
                    reading
                        .node_completion
                        .as_ref()
                        .map(|(exit, lines, _, _)| (*exit, lines))
                        .or_else(|| {
                            reading
                                .build_completion
                                .as_ref()
                                .map(|(exit, lines, _)| (*exit, lines))
                        })
                });
            let outcome = completion
                .map_or(Some(EngramExecutionOutcome::Unknown), |(exit, lines)| {
                    engram_check_command_outcome(&command, exit, lines)
                });
            (turn, check_id, outcome)
        });
        // Reuse the launcher's own no-stage record, off the state lock, even
        // when its diagnostic check has left the bounded local collection.
        let observed_launcher = observed_launcher.filter(|(_, _, use_reading)| {
            exit != Some(EngramCommandExit::NotFinished)
                && if *use_reading {
                    reading.launcher_ran_no_stage
                } else {
                    engram_launcher_output_ran_no_stage(output)
                }
        });
        // The session's worktree, resolved off the lock for overlap marking,
        // and those of the writers not resolved yet.
        let workdir_worktree = engram_worktree_root(FsPath::new(&workdir));
        let resolved_writers = engram_resolve_writer_worktrees(unresolved_writers);
        let published_unassociated_notices = (|| -> Vec<String> {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // Before any writer is counted below, in this same hold of the lock.
            engram_note_writer_worktrees(&mut inner, resolved_writers);
            let Some(index) = inner.find_session_index(session_id) else {
                return Vec::new();
            };
            // Whether the session's grant may take this end, decided in the
            // section that applies it.
            let disposition = claude_observation_disposition(&inner.sessions[index], provenance);
            engram_note_session_worktree(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                &workdir,
                workdir_worktree,
            );
            // A command whose start was reported fenced the carried checks of
            // other sessions then, by its line and where it may write. One whose
            // start TermAl was never told (a runtime that reports only a
            // command's end) may have written wherever the session writes.
            let in_running_worktrees = inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(running, _)| running == key);
            let is_terminal = exit != Some(EngramCommandExit::NotFinished);
            let start_reported = if let Some(attribution) = ReportedStartAttribution::resolve(
                &inner.sessions[index],
                provenance,
                reported_start_provenance,
                producing_runtime,
            ) {
                inner.engram_reported_command_starts.observe_finish(
                    session_id,
                    attribution.provider,
                    attribution.runtime,
                    explicit_command_id(key, explicit_id),
                    reported_command,
                    reported_command_conflicted,
                    attribution.completion_turn_generation,
                    in_running_worktrees,
                    is_terminal,
                )
            } else {
                in_running_worktrees && !reported_command_conflicted
            };
            if is_terminal && in_running_worktrees {
                inner
                    .engram_reported_command_starts
                    .note_worktree_finished(session_id, key);
            }
            engram_mark_checks_overlapped_by(
                &mut inner,
                index,
                if start_reported {
                    EngramWriterAct::Presence
                } else {
                    EngramWriterAct::UnreportedCommand
                },
            );
            // Only a check of the grant the session runs under can be reported;
            // one a grant left behind as it ended takes no closing snapshot.
            let host_turn_ref =
                runtime_observation_check_owner(&inner.sessions[index]).map(str::to_owned);
            let running_check = |check: &EngramTurnCheck| {
                check.key == key
                    && check.end.is_none()
                    && host_turn_ref.as_deref() == Some(check.host_turn_ref.as_str())
            };
            let root_provenance = engram_turn_root_capture_locked(&inner, session_id);
            // A session in a turn now was in one while the check ran. Its turn
            // start or its own reports marked the check already; this catches a
            // turn that began where no mark was made.
            let ending_check_root = inner.sessions[index]
                .engram
                .active_turn_checks
                .iter()
                .find(|check| running_check(check))
                .map(|check| plain_writer_root(&check.target.root));
            let other_writer = ending_check_root
                .as_deref()
                .and_then(|root| engram_other_writer_cause_cached(&mut inner, index, root));
            // The check ends here and a background gate's is carried or refused
            // by what fenced it: reconciled first with every retained hazard
            // (`claude_interference.rs`).
            engram_reconcile_claude_consumer(&mut inner, index);
            // A launcher full gate's batch members, read from the root table
            // before the session is borrowed, with the fences their claims had at
            // the launch; used only if it is carried below
            // (`batch_binds.rs`). A launch whose held claims could not be
            // read binds none of them, and their holder is told.
            let (launch_bind_targets, unbindable_lines) = inner.sessions[index]
                .engram
                .active_turn_checks
                .iter()
                .find(|check| running_check(check))
                .filter(|check| engram_check_is_launcher_full(&check.command))
                .map(|check| {
                    engram_launch_batch_members(
                        &inner,
                        index,
                        session_id,
                        check,
                        launch_held.as_ref(),
                    )
                })
                .unwrap_or_default();
            let published_unassociated_notices = if exit != Some(EngramCommandExit::NotFinished)
                && disposition == ClaudeObservationDisposition::Current
            {
                collect_unassociated_launch_notices_locked(&mut inner, index, session_id)
            } else {
                Vec::new()
            };
            let ending_execution_id =
                test_run_command_execution_id(&inner.sessions[index], provenance, key);
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            // A `cd` the command made counts from now on, if it ran; a replaced
            // runtime's shell is not the session's.
            if disposition != ClaudeObservationDisposition::Replaced {
                engram_settle_shell_move(record, key, effective_exit);
            }
            if exit != Some(EngramCommandExit::NotFinished) {
                record.engram.running_command_keys.remove(key);
                record.engram.evicted_running_command_keys.remove(key);
                record.engram.running_command_started_at.remove(key);
                engram_forget_running_codex_test_for_execution(
                    &mut record.engram,
                    key,
                    Some(&ending_execution_id),
                );
                record.engram.withheld_command_keys.remove(key);
                record.engram.uncredited_command_notice_keys.remove(key);
                record.engram.finish_uncredited_command_notice_owner(key);
                record.engram.pending_detached_launcher_notices.remove(key);
                record
                    .engram
                    .running_command_worktrees
                    .retain(|(running, _)| running != key);
            }
            // An end of another turn's or a replaced runtime's command ends none
            // of the grant's checks: it is kept for no grant and the live grant
            // is excluded from it (`claude/outstanding_work.rs`). One a turn no
            // prompt owns hides is kept as unassigned, and still ends a check its
            // own key started.
            if let Some((turn, check_id, outcome)) = &observed_completion {
                observe_runtime_unadmitted_captured_end(
                    record,
                    provenance,
                    &EngramRecorderObservation::CommandFinished {
                        key,
                        command,
                        reported_command,
                        output,
                        exit,
                        runtime_output_cut,
                    },
                    turn,
                    check_id,
                    None,
                    *outcome,
                );
            }
            if let Some((turn, check_id, _)) = &observed_launcher
                && runtime_unadmitted_trace(record, provenance).is_some_and(|trace| {
                    trace.host_turn_ref == *turn
                        && trace
                            .commands
                            .iter()
                            .rev()
                            .find(|entry| entry.tool_key == key)
                            .is_some_and(|entry| entry.check.host_check_id == *check_id)
                })
            {
                // Only EO receives the no-test outcome. Native diagnostics retain
                // the actual process exit and their independently read artifacts.
                observe_runtime_unadmitted_command(
                    record,
                    provenance,
                    &EngramRecorderObservation::CommandFinished {
                        key,
                        command,
                        reported_command,
                        output,
                        exit: Some(EngramCommandExit::Unknown),
                        runtime_output_cut,
                    },
                );
            }
            if let Some((turn, check_id, binding, outcome, _)) = &observed_declared {
                observe_runtime_unadmitted_declared_end(
                    record,
                    provenance,
                    &EngramRecorderObservation::CommandFinished {
                        key,
                        command,
                        reported_command,
                        output,
                        exit,
                        runtime_output_cut,
                    },
                    turn,
                    check_id,
                    binding,
                    *outcome,
                );
            }
            if test_run_finish_policy == TestRunFinishPolicy::Skip {
                if disposition == ClaudeObservationDisposition::Foreign {
                    claude_exclude_observation(
                        record,
                        disposition,
                        provenance,
                        &EngramRecorderObservation::CommandFinished {
                            key,
                            command,
                            reported_command,
                            output,
                            exit: effective_exit,
                            runtime_output_cut,
                        },
                    );
                }
                return published_unassociated_notices;
            }
            claude_exclude_observation(
                record,
                disposition,
                provenance,
                &EngramRecorderObservation::CommandFinished {
                    key,
                    command,
                    reported_command,
                    output,
                    exit: effective_exit,
                    runtime_output_cut,
                },
            );
            // An end under the key of a check a turn boundary closed with outcome
            // Unknown, with no check running under that key: told to the holder
            // once, with its exit status and the command it was reported for,
            // whichever turn it arrives in, and the closure retired; never a
            // second outcome. It is told as what was observed, not as that check's
            // end: a runtime may reuse a key for another command, report a start
            // that starts no check, or name a command by a title only. A check
            // started under the key since retired the closure, so its own end is
            // never told here.
            if effective_exit != Some(EngramCommandExit::NotFinished)
                && !record
                    .engram
                    .active_turn_checks
                    .iter()
                    .any(|check| check.key == key && check.end.is_none())
                && let Some(position) = record
                    .engram
                    .unended_check_closures
                    .iter()
                    .position(|closed| closed.key == key)
                && let Some(closed) = record.engram.unended_check_closures.remove(position)
            {
                engram_publish_check_notice(
                    session_id,
                    &mut record.engram,
                    engram_late_end_line(&closed.command, command, effective_exit),
                    &mut std::io::stderr(),
                );
            }
            if disposition.excludes_live_grant() {
                return published_unassociated_notices;
            }
            let workers = record.engram.capture_workers.clone();
            let Some(position) = record
                .engram
                .active_turn_checks
                .iter()
                .position(|check| running_check(check))
            else {
                return published_unassociated_notices;
            };
            // A launcher full gate whose result marks only its launch is carried
            // past this turn until its run settles, or dropped when it can earn
            // no credit (`carried.rs`).
            let launch = engram_launch_disposition(
                &record.engram.active_turn_checks[position].command,
                effective_exit.unwrap_or(EngramCommandExit::Unknown),
            );
            let launch = match launch {
                EngramLaunchDisposition::Carry => {
                    let check = &record.engram.active_turn_checks[position];
                    // An ordinary ACP launch may end without command text. Its
                    // unchanged captured start still identifies the launch. An
                    // explicitly reported command must match, even if unrecognized.
                    let matches =
                        engram_check_end_matches(check, &reading, starting_check.as_ref())
                            || (reported_command.is_none()
                                && !check.command.literal_pipe
                                && engram_check_start_matches(check, starting_check.as_ref()));
                    if matches {
                        EngramLaunchDisposition::Carry
                    } else {
                        EngramLaunchDisposition::Drop(ENGRAM_LAUNCH_DROP_ASSOCIATION)
                    }
                }
                other => other,
            };
            match launch {
                EngramLaunchDisposition::Ordinary => {}
                EngramLaunchDisposition::Carry => {
                    let mut launched = record.engram.active_turn_checks.remove(position);
                    if let Some(cause) = other_writer {
                        launched.note_overlap(|| cause);
                    }
                    if let Some(line) = engram_carry_check(record, launched, launch_bind_targets) {
                        eprintln!("engram> session={session_id} {line}");
                        record.engram.set_pending_source_root_line(line);
                    }
                    for line in unbindable_lines {
                        eprintln!("engram> session={session_id} {line}");
                        record.engram.set_pending_source_root_line(line);
                    }
                    return published_unassociated_notices;
                }
                EngramLaunchDisposition::Drop(why) => {
                    let dropped = record.engram.active_turn_checks.remove(position);
                    // A refused invocation may still have started a run.
                    if engram_dropped_launch_may_have_run(why) {
                        engram_note_unmatched_launch(
                            record,
                            &dropped.target.root,
                            &dropped.started_at,
                        );
                    }
                    let line = engram_dropped_launch_line(&dropped.command, why);
                    eprintln!("engram> session={session_id} {line}");
                    record.engram.set_pending_source_root_line(line);
                    return published_unassociated_notices;
                }
            }
            let still_running_started_at = (exit == Some(EngramCommandExit::NotFinished))
                .then(|| record.engram.running_command_started_at.get(key).copied())
                .flatten();
            let check = &mut record.engram.active_turn_checks[position];
            if let Some(cause) = other_writer {
                check.note_overlap(|| cause);
            }
            // A provider's background reply can carry the original explicit RUN
            // locator without ending the process. Keep a simple launcher check
            // open for the existing native running/carry and terminal owners.
            if exit == Some(EngramCommandExit::NotFinished)
                && check.command.simple
                && !check.command.literal_pipe
                && EngramHost::launcher_arguments(&check.command).is_some()
                && engram_check_end_matches(check, &reading, starting_check.as_ref())
            {
                return published_unassociated_notices;
            }
            engram_record_check_end(
                check,
                reading,
                starting_check.as_ref(),
                #[cfg(test)]
                output,
                effective_exit,
                runtime_output_cut,
                &workers,
                root_provenance,
                &self.capture_lifetime,
                self.clone(),
                session_id.to_owned(),
            );
            if let Some(end) = check.end.as_mut() {
                end.still_running_started_at = still_running_started_at;
            }
            published_unassociated_notices
        })();
        self.publish_unassociated_launch_notices(session_id, published_unassociated_notices);
    }

    pub(crate) fn publish_unassociated_launch_notices(
        &self,
        session_id: &str,
        notices: Vec<String>,
    ) {
        for notice in notices {
            if let Err(err) = self.push_message(
                session_id,
                Message::Text {
                    attachments: Vec::new(),
                    id: self.allocate_message_id(),
                    timestamp: stamp_now(),
                    author: Author::System,
                    text: notice,
                    expanded_text: None,
                    source: None,
                },
            ) {
                eprintln!(
                    "runtime state warning> failed to record the unassociated launch notice of session `{session_id}`: {err:#}"
                );
            }
        }
    }

    /// A command in `session_id` will never report its end (Claude's Bash call
    /// was denied): it no longer counts as running beside later checks, a
    /// check it started is dropped, since it never ran and would otherwise
    /// stay open to writes until the turn ends, and a `cd` it would have made
    /// moves nothing. Its existing execution observation retains the original
    /// start and the unknown terminal boundary without claiming verification.
    /// Treats `key` as a provider-supplied explicit ID (`Some(key)`); ID-less
    /// fallback callers must use `note_engram_command_abandoned_with_id` with
    /// `explicit_id: None`.
    pub(crate) fn note_engram_command_abandoned(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
    ) {
        self.note_engram_command_abandoned_with_id(
            session_id,
            provenance,
            None,
            None,
            key,
            Some(key),
        );
    }

    pub(crate) fn note_engram_command_abandoned_with_id(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        reported_start_provenance: Option<&EngramObservationProvenance>,
        producing_runtime: Option<&RuntimeToken>,
        key: &str,
        explicit_id: Option<&str>,
    ) {
        self.observe_test_command_end(
            session_id,
            provenance,
            key,
            Some(EngramCommandExit::Unknown),
        );
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if let Some(index) = inner.find_session_index(session_id) {
            if let Some(attribution) = ReportedStartAttribution::resolve(
                &inner.sessions[index],
                provenance,
                reported_start_provenance,
                producing_runtime,
            ) {
                inner.engram_reported_command_starts.note_abandoned(
                    session_id,
                    attribution.provider,
                    attribution.runtime,
                    explicit_command_id(key, explicit_id),
                );
            }
            for id in Self::pending_launcher_outputs_locked(&inner, index, provenance, key) {
                inner.sessions[index].pending_launcher_outputs.remove(&id);
            }
            let disposition = claude_observation_disposition(&inner.sessions[index], provenance);
            claude_exclude_observation(
                &mut inner.sessions[index],
                disposition,
                provenance,
                &EngramRecorderObservation::CommandAbandoned { key },
            );
            if disposition == ClaudeObservationDisposition::Unowned {
                // The adopted trace is durable even when this path only
                // wakes the delta writer.
                inner.stamp_session_at_index(index);
                if let Err(error) = self.persist_internal_locked(&inner) {
                    eprintln!("[termal] failed to persist an abandoned unowned command: {error:#}");
                }
            }
            let record = &mut inner.sessions[index];
            let engram = &mut record.engram;
            engram.running_command_keys.remove(key);
            engram.evicted_running_command_keys.remove(key);
            engram.running_command_started_at.remove(key);
            engram.withheld_command_keys.remove(key);
            engram.uncredited_command_notice_keys.remove(key);
            engram.finish_uncredited_command_notice_owner(key);
            engram.pending_detached_launcher_notices.remove(key);
            engram
                .running_command_worktrees
                .retain(|(running, _)| running != key);
            engram
                .active_turn_checks
                .retain(|check| check.key != key || check.end.is_some());
            if let Some(shell) = engram.shell_directory.as_mut()
                && shell
                    .pending
                    .as_ref()
                    .is_some_and(|(moving, _)| moving == key)
            {
                shell.pending = None;
            }
        }
    }

    /// The user wrote at `path` through TermAl itself (a file save, a Git
    /// file action, a terminal command starting or ending): a check still
    /// open to writes in any session of that worktree may read what changed.
    pub(crate) fn note_engram_host_write(&self, path: &FsPath) {
        // The written path's worktree is resolved off the lock, and only
        // while some check is open. A check that opens after this look is
        // caught by the mark each write takes as it ends.
        let any_open = self
            .inner
            .lock()
            .expect("state mutex poisoned")
            .sessions
            .iter()
            .any(engram_has_open_check);
        if !any_open {
            return;
        }
        let workspace = engram_worktree_root(path);
        let cause = format!("TermAl wrote {}", path.display());
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        engram_mark_open_checks_in_worktrees(&mut inner, &[Some(workspace)], &cause);
    }

    /// Resolves off the state lock the worktree `session_id` works in and
    /// keeps it on its record (`workdir_worktree`), so the marks its turn
    /// start makes under the lock (`engram_note_turn_started`), and its count
    /// as a writer while the turn runs (`engram_other_writer_cause`), name its
    /// own worktree rather than every one: a session that has reported no
    /// command or edit since TermAl started (a chat-only turn) would
    /// otherwise count as writing anywhere. Called before a turn starts.
    pub(crate) fn note_engram_session_worktree_off_lock(&self, session_id: &str) {
        let workdir = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            inner.sessions[index].session.workdir.clone()
        };
        let workdir_worktree = engram_worktree_root(FsPath::new(&workdir));
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        engram_note_session_worktree(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            &workdir,
            workdir_worktree,
        );
    }

    /// The agent reported a file edit in `session_id`: any check still open to
    /// writes may see content the edit changed, in this session or in
    /// another of the same worktree. `target` is the file the tool named, if
    /// any; it only names the edit in a refusal and fences nothing by itself.
    pub(crate) fn note_engram_workspace_edit(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        target: Option<&str>,
    ) {
        // The session's worktree, resolved off the lock for overlap marking.
        let workdir = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            inner.sessions[index].session.workdir.clone()
        };
        let workdir_worktree = engram_worktree_root(FsPath::new(&workdir));
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        // An edit the session's grant may not take is kept for no grant, and
        // the live grant is excluded from it, in this same section.
        let disposition = claude_observation_disposition(&inner.sessions[index], provenance);
        claude_exclude_observation(
            &mut inner.sessions[index],
            disposition,
            provenance,
            &EngramRecorderObservation::WorkspaceEdit { target },
        );
        engram_note_session_worktree(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            &workdir,
            workdir_worktree,
        );
        engram_mark_checks_overlapped_by(&mut inner, index, EngramWriterAct::Edit);
        for check in &mut inner.sessions[index].engram.active_turn_checks {
            if check.open_to_writes() {
                check.note_overlap(|| match target {
                    Some(target) => format!("an edit of its own session to {target}"),
                    None => "an edit of its own session".to_owned(),
                });
            }
        }
        // An edit report is not placed, even when its tool named a file, so
        // it fences every carried check of the session whose run is still
        // going.
        engram_fence_carried_checks_for_edit(&mut inner.sessions[index], target);
    }
}

pub(crate) fn collect_unassociated_launch_notices_locked(
    inner: &mut StateInner,
    index: usize,
    session_id: &str,
) -> Vec<String> {
    let mut notices = Vec::new();
    let mut resolved = Vec::new();
    for run_id in &inner.sessions[index].engram.turn_registered_bound_runs {
        if inner.sessions[index]
            .engram
            .unassociated_launch_notice_runs
            .iter()
            .any(|warned| warned == run_id)
        {
            resolved.push(run_id.clone());
            continue;
        }
        let Some(registration) = inner.test_run_registrations.get(run_id) else {
            resolved.push(run_id.clone());
            continue;
        };
        if registration.initiating_session_id != session_id
            || !engram_verification_record_registration_bound(registration)
        {
            resolved.push(run_id.clone());
            continue;
        }
        match registration.verification_record.as_ref() {
            Some(TestRunVerificationAck::Unassociated { reason, .. }) => {
                notices.push((
                    run_id.clone(),
                    registration.worktree.clone(),
                    reason.clone(),
                    true,
                ));
                resolved.push(run_id.clone());
                continue;
            }
            None
            | Some(
                TestRunVerificationAck::Received { .. }
                | TestRunVerificationAck::BindingRetry { .. },
            ) => {}
            Some(_) => {
                resolved.push(run_id.clone());
                continue;
            }
        }
        if inner
            .test_run_observations
            .index()
            .artifact_run(run_id)
            .next()
            .is_some()
        {
            resolved.push(run_id.clone());
            continue;
        }
        if let Some(reason) = engram_verification_record_unassociable_locked(inner, registration) {
            notices.push((run_id.clone(), registration.worktree.clone(), reason, false));
            resolved.push(run_id.clone());
        }
    }
    let record = inner
        .session_mut_by_index(index)
        .expect("session index should be valid");
    if !resolved.is_empty() {
        record
            .engram
            .turn_registered_bound_runs
            .retain(|id| !resolved.iter().any(|done| done == id));
    }
    let mut published = Vec::new();
    for (run_id, worktree, reason, already_unassociated) in notices {
        if !record
            .engram
            .unassociated_launch_notice_runs
            .iter()
            .any(|warned| warned == &run_id)
        {
            if record.engram.unassociated_launch_notice_runs.len() >= 64 {
                record.engram.unassociated_launch_notice_runs.pop_front();
            }
            record
                .engram
                .unassociated_launch_notice_runs
                .push_back(run_id.clone());
            let notice = if already_unassociated {
                format!(
                    "[TermAl] Registered test run `{run_id}` is already unassociated (no host verification credit): {reason}. Registration tracks the run, but a direct launcher invocation that unambiguously reports this run's directory is required for host verification credit."
                )
            } else {
                let remedy = engram_unassociated_launch_remedy(
                    record.session.agent,
                    &record.session.workdir,
                    &worktree,
                );
                format!(
                    "[TermAl] Registered test run `{run_id}` currently has no associated or open direct launcher observation ({reason}). Registration tracks the run, but without an unambiguous direct launcher observation it cannot earn host verification credit; {remedy}."
                )
            };
            eprintln!("engram> session={session_id} {notice}");
            record.engram.set_pending_source_root_line(notice.clone());
            published.push(notice);
        }
    }
    published
}
