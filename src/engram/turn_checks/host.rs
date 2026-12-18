//! `EngramHost`: what the rest of the host may ask of the Engram host
//! component's check machinery (docs/features/host-architecture.md, sections
//! 5.2 and 9).
//!
//! Owns the facade and nothing else: the typed observation a provider's
//! recorder reports, the host facts the routes, the turn dispatch, the
//! test-run tick report, the exit a runtime's own result
//! states, and custody of command ends that arrive after their original turn.
//! Observed facts and registered native verification retain separate owners.
//!
//! Does not own the checks, their captures, the overlap marking, the carried
//! facts or observation delivery: those stay in the modules
//! `lifecycle.rs`, `carried.rs`, `reported_ends.rs`,
//! `engram/check/recognition.rs`, `engram/check/launcher_stages.rs` and
//! `engram/check/one_call.rs`, which only the
//! component and this facade name. Source roots, ordinary dispatch and
//! project settings keep their own entry points.
use crate::claude::{ClaudeHazardCause, EngramObservationProvenance};
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_acp_command_exit, engram_check_command,
    engram_check_fingerprint, engram_claude_command_exit, engram_codex_command_exit,
    engram_normalized_check_fingerprint, engram_observed_focused_launch,
};
use crate::engram::source::apply_engram_named_root_selection_locked;
use crate::engram::turn_checks::carried::{
    EngramCarriedCheck, EngramCarriedLaunchMarker, EngramLaunchDisposition, EngramWriterAct,
    engram_carried_checks_association_reset_lines, engram_carried_lost_to_restart_line,
    engram_check_is_launcher_full, engram_git_run_directory, engram_is_simple_full_launcher,
    engram_launch_disposition, engram_launcher_words, engram_parse_time,
};
use crate::engram::turn_checks::claude_interference::{
    engram_claude_current_restriction, engram_interference_tick, engram_reconcile_claude_work,
    engram_reconcile_orphaned_claude_work,
};
use crate::engram::turn_checks::lifecycle::{
    engram_close_unended_checks, engram_mark_checks_overlapped_by, engram_note_turn_started,
    engram_publish_check_notice, engram_session_worktree, engram_turn_named_root_key,
};
use crate::engram::turn_checks::reported_ends::{
    CodexReportedEndOutcome, ReportedEndTargetFilter, engram_close_reported_end_carries,
    engram_take_stranded_reported_ends, reported_command_identity,
    reported_command_matches_carried, reported_command_matches_observation,
};
use crate::engram::unadmitted::start_ordinary_runtime_observation;
use crate::session::{AcpAgent, RuntimeToken};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::test_run::TestRunCommandObservation;
use serde_json::Value;
use std::path::{Path as FsPath, PathBuf};

/// The Engram host component, as the rest of the host reaches it.
pub(crate) struct EngramHost<'a> {
    state: &'a AppState,
}

impl AppState {
    pub(crate) fn engram_host(&self) -> EngramHost<'_> {
        EngramHost { state: self }
    }
}

/// What a provider's recorder saw in a session: one event of a command the
/// runtime runs, by the key the runtime gave it, or an edit the agent
/// reported, which names no path.
pub(crate) enum EngramRecorderObservation<'a> {
    /// The runtime started the command `key`, running `ran` in `cwd` where
    /// it said so.
    CommandStarted {
        key: &'a str,
        ran: Option<&'a str>,
        cwd: Option<&'a str>,
    },
    /// The runtime said again what the running command `key` runs or where,
    /// without starting or ending it.
    CommandDescribed {
        key: &'a str,
        ran: Option<&'a str>,
        cwd: Option<&'a str>,
    },
    /// The runtime reported a result for `key`. An explicit NotFinished
    /// result is a nonterminal background reply, never a process end.
    CommandFinished {
        key: &'a str,
        /// Transcript label, which may be only a provider's tool title.
        command: &'a str,
        /// Actual command text supplied at completion, separate from its label.
        reported_command: Option<&'a str>,
        output: &'a str,
        exit: Option<EngramCommandExit>,
        runtime_output_cut: bool,
    },
    /// The command `key` will never report its end.
    CommandAbandoned { key: &'a str },
    /// The agent reported a file edit, with the file its tool named where it
    /// named one. The target is shown as the tool gave it, for diagnostics
    /// only: an edit fences whatever it names.
    WorkspaceEdit { target: Option<&'a str> },
}

impl EngramHost<'_> {
    /// Presents a native run's withheld-credit diagnostic under the state lock.
    pub(crate) fn native_run_withheld(record: &mut SessionRecord, line: String) {
        engram_publish_check_notice(
            &record.session.id,
            &mut record.engram,
            line,
            &mut std::io::stderr(),
        );
    }

    /// Publish the running card after capturing launch interference and
    /// before resolving the command target. A failed upsert stops the start.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn command_started_with_card(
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
        mut publish_card: impl FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.state.note_engram_command_started_with_card(
            session_id,
            provenance,
            reported_start_provenance,
            producing_runtime,
            key,
            explicit_id,
            is_acp_progress_update,
            reported_command_conflicted,
            ran,
            cwd,
            observed_interference_tick,
            &mut publish_card,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn command_finished_reported(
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
        self.state.note_engram_command_finished_reported_with_id(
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
        );
    }

    pub(crate) fn command_abandoned(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        reported_start_provenance: Option<&EngramObservationProvenance>,
        producing_runtime: Option<&RuntimeToken>,
        key: &str,
        explicit_id: Option<&str>,
    ) {
        self.state.note_engram_command_abandoned_with_id(
            session_id,
            provenance,
            reported_start_provenance,
            producing_runtime,
            key,
            explicit_id,
        );
    }

    /// Match the original start before flushing the transcript, then
    /// resolve the described target only if the flush succeeded.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn command_described_with_flush(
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
        self.state.note_engram_command_described_with_flush(
            session_id,
            provenance,
            reported_start_provenance,
            producing_runtime,
            key,
            explicit_id,
            reported_command_conflicted,
            ran,
            cwd,
            flush,
        )
    }

    /// Reports what a recorder saw in `session_id`, produced as `provenance`
    /// says. Command locations and edits still mark interference with other
    /// checks. Each handler validates runtime and turn provenance under the
    /// state lock before attributing facts to an ordinary observation.
    /// Foreign or unowned work makes source attribution uncertain
    /// (`claude/outstanding_work.rs`).
    pub(crate) fn observe(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        observation: EngramRecorderObservation<'_>,
    ) {
        match observation {
            EngramRecorderObservation::CommandStarted { key, ran, cwd } => {
                self.state
                    .note_engram_command_started(session_id, provenance, key, ran, cwd);
            }
            EngramRecorderObservation::CommandDescribed { key, ran, cwd } => {
                self.state
                    .note_engram_command_described(session_id, provenance, key, ran, cwd);
            }
            EngramRecorderObservation::CommandFinished {
                key,
                command,
                reported_command,
                output,
                exit,
                runtime_output_cut,
            } => {
                self.state.note_engram_command_finished_reported(
                    session_id,
                    provenance,
                    key,
                    command,
                    reported_command,
                    output,
                    exit,
                    runtime_output_cut,
                );
            }
            EngramRecorderObservation::CommandAbandoned { key } => {
                self.state
                    .note_engram_command_abandoned(session_id, provenance, key);
            }
            EngramRecorderObservation::WorkspaceEdit { target } => {
                self.state
                    .note_engram_workspace_edit(session_id, provenance, target);
            }
        }
    }

    /// The user wrote at `path` through TermAl itself: a file save, a Git
    /// file action, a terminal command starting or ending.
    pub(crate) fn host_write(&self, path: &FsPath) {
        self.state.note_engram_host_write(path);
    }

    /// The session in `record` is composing the prompt of a turn it starts:
    /// a check an earlier turn left live with no end reported (its close
    /// repeated a cached report or was skipped) is closed with outcome
    /// Unknown, and the holder line that says so is published now, so this
    /// very prompt carries it. The closed checks leave the live checks, so the
    /// next ordinary start does not close them again (`engram_close_unended_checks`).
    /// Called under the state lock, by the dispatch that holds it, before the
    /// prompt's host line is composed.
    pub(crate) fn turn_prompt_composing(record: &mut SessionRecord) {
        for line in engram_close_unended_checks(&mut record.engram, None, "the next turn's start") {
            engram_publish_check_notice(
                &record.session.id,
                &mut record.engram,
                line,
                &mut std::io::stderr(),
            );
        }
        record
            .engram
            .active_turn_checks
            .retain(|check| check.end.is_some());
    }

    /// The runtime `exited` of the session in `record` exited: every Codex
    /// test carried under it until its end is reported is closed with outcome
    /// Unknown, since no end can come from it any more, and its holder told
    /// (`engram_close_reported_end_carries`). Called under the state lock, by
    /// the exit handler, once it matched the exiting runtime to the session.
    pub(crate) fn runtime_exited(record: &mut SessionRecord, exited: &RuntimeToken) {
        engram_close_reported_end_carries(record, exited);
    }

    /// The runtime of the session in `record` was cleared (stopped, reset or
    /// gone): every Codex test carried under a runtime that is no longer the
    /// session's, still waiting for its end, is closed with outcome Unknown,
    /// since no end of it can reach the host any more, and its holder told
    /// (`engram_take_stranded_reported_ends`). Called under the state lock,
    /// by `SessionRecord::clear_runtime`, once the runtime is cleared.
    pub(crate) fn runtime_cleared(record: &mut SessionRecord) {
        let session_id = record.session.id.clone();
        for line in engram_take_stranded_reported_ends(record) {
            engram_publish_check_notice(
                &session_id,
                &mut record.engram,
                line,
                &mut std::io::stderr(),
            );
        }
    }

    /// A turn of `session_id` is about to start: its worktree is resolved
    /// off the state lock for the marks the start makes under it.
    pub(crate) fn turn_starting(&self, session_id: &str) {
        self.state.note_engram_session_worktree_off_lock(session_id);
        // Retained runs of the opened work are read back in the background,
        // never on this caller's thread.
        self.state
            .schedule_engram_retained_run_reads(Some(session_id));
    }

    /// The turn of the session at `index` started. Called under the state
    /// lock, by the dispatch that holds it.
    pub(crate) fn turn_started(inner: &mut StateInner, index: usize) {
        // A follow-up can reuse a workdir recreated since the last turn.
        let record = &inner.sessions[index];
        if record.is_local_session() {
            inner.note_workspace_watch_root(std::path::Path::new(&record.session.workdir));
        }
        let generation = inner.sessions[index].active_turn_generation;
        apply_engram_named_root_selection_locked(inner, index, generation, false);
        engram_note_turn_started(inner, index);
        start_ordinary_runtime_observation(inner, index);
    }

    /// A turn of the session at `index` began beside the turn it is already
    /// running (a Claude turn no prompt owns): it may now write under a check
    /// another session of its worktree has open, while the commands of the
    /// session's own turn go on. Called under the state lock.
    pub(crate) fn turn_running_beside(inner: &mut StateInner, index: usize) {
        engram_mark_checks_overlapped_by(inner, index, EngramWriterAct::Presence);
    }

    /// Where the session in `record` may write now: its workdir's worktree,
    /// as last resolved (`None` when never resolved, so any), and its observed
    /// turn's named source root. For outstanding Claude work
    /// registered now (`claude/outstanding_work.rs`).
    pub(crate) fn session_write_locations(record: &SessionRecord) -> Vec<Option<String>> {
        let mut locations = vec![engram_session_worktree(record)];
        if let Some(root) = engram_turn_named_root_key(record) {
            let root = Some(root);
            if !locations.contains(&root) {
                locations.push(root);
            }
        }
        locations
    }

    /// The next instant of the interference clock
    /// (`claude_interference.rs`).
    pub(crate) fn interference_tick() -> u64 {
        engram_interference_tick()
    }

    /// The outstanding Claude work `keys` of the session at `owner` was
    /// registered, promoted or placed further: every captured check and
    /// ordinary observation it may overlap is reconciled with it
    /// (`engram_reconcile_claude_work`). Called under the state lock.
    pub(crate) fn reconcile_claude_work(inner: &mut StateInner, owner: usize, keys: &[String]) {
        engram_reconcile_claude_work(inner, owner, keys);
    }

    /// The deleted session `session_id` left its outstanding Claude work on
    /// the host (`engram_reconcile_orphaned_claude_work`). Called under the
    /// state lock, in the section that removes the session.
    pub(crate) fn reconcile_orphaned_claude_work(inner: &mut StateInner, session_id: &str) {
        engram_reconcile_orphaned_claude_work(inner, session_id);
    }

    /// Why a check of the session at `index` starting now in the worktree
    /// with key `root` would be fenced by another session's or a deleted
    /// session's Claude work (`engram_claude_current_restriction`). Called
    /// under the state lock.
    pub(crate) fn claude_current_restriction(
        inner: &mut StateInner,
        index: Option<usize>,
        root: &str,
    ) -> Option<ClaudeHazardCause> {
        engram_claude_current_restriction(inner, index, root)
    }

    /// Whether the command line `line` is a recognised, simple full-gate
    /// launch (`engram_is_simple_full_launcher`).
    pub(crate) fn is_simple_full_launcher_line(line: &str) -> bool {
        engram_check_command(line).is_some_and(|command| engram_is_simple_full_launcher(&command))
    }

    /// The existing command recognizer, for run visibility without granting credit.
    pub(crate) fn recognized_check(line: &str) -> Option<EngramCheckCommand> {
        engram_check_command(line)
    }

    /// The check machinery's canonical identity for an already recognized command.
    pub(crate) fn check_fingerprint(command: &EngramCheckCommand) -> String {
        engram_check_fingerprint(command)
    }

    /// Canonical identity of a registered check's already normalised argv.
    pub(crate) fn normalized_check_fingerprint(command: &str) -> String {
        engram_normalized_check_fingerprint(command)
    }

    /// The existing launcher's arguments, without adding a recognition rule.
    pub(crate) fn launcher_arguments(command: &EngramCheckCommand) -> Option<Vec<String>> {
        engram_launcher_words(command)
    }

    /// A provider may reply with a focused launcher's explicit locator while its
    /// process is still running. Forward only this nonterminal reply to the
    /// existing observation owner; ordinary Running transcript updates stay
    /// presentation-only, as do full launchers. No terminal proof is supplied here.
    pub(crate) fn is_nonterminal_launcher_reply(
        command: &str,
        exit: Option<EngramCommandExit>,
    ) -> bool {
        exit == Some(EngramCommandExit::NotFinished)
            && engram_check_command(command)
                .or_else(|| {
                    engram_observed_focused_launch(command, &EngramObservationProvenance::Ambient)
                })
                .is_some_and(|check| {
                    check.simple
                        && !check.literal_pipe
                        && !engram_check_is_launcher_full(&check)
                        && engram_launcher_words(&check).is_some()
                })
    }

    /// Whether a recognized command is a full launcher run.
    pub(crate) fn is_full_launcher(command: &EngramCheckCommand) -> bool {
        engram_check_is_launcher_full(command)
    }

    /// Whether this result describes a launch rather than the test run's end.
    pub(crate) fn is_launch_only(command: &EngramCheckCommand, exit: EngramCommandExit) -> bool {
        !matches!(
            engram_launch_disposition(command, exit),
            EngramLaunchDisposition::Ordinary
        )
    }

    /// Resolves the check component's artifact directory; call outside StateInner.
    pub(crate) fn run_artifact_directory(root: &FsPath) -> Option<PathBuf> {
        engram_git_run_directory(root)
    }

    /// Parses the timestamp format accepted by the existing carried-run matcher.
    pub(crate) fn check_timestamp(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        engram_parse_time(value)
    }

    /// The test-run index ticked: a carried gate's terminal record is read as
    /// soon as the tick finds it. Its one caller, the test-run index thread,
    /// is not built into tests, which call the poll directly.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn test_run_tick(&self) {
        self.state.poll_engram_carried_runs();
        // The automatic Engram retries have their own tick thread
        // (`spawn_engram_retry_tick`), so a slow Engram never holds up
        // carried-gate polling or the test-run index.
        self.state.schedule_engram_root_reclamation(false);
        // The startup read of retained runs, until every store had one.
        self.state.schedule_engram_retained_run_reads(None);
    }

    /// The exit a Codex command item states.
    pub(crate) fn codex_command_exit(item: &Value) -> EngramCommandExit {
        engram_codex_command_exit(item)
    }

    /// Codex reported, on `session_id`'s own thread, the end of the command
    /// its item `key` names in a turn that is no longer running, an end the
    /// turn's events otherwise drop. It is taken only for a Codex test of that
    /// session carried since its turn closed under exactly that item key
    /// (`note_engram_reported_end`); the transcript is not touched. Returns
    /// whether it was taken.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn codex_reported_end(
        &self,
        session_id: &str,
        key: &str,
        command: &str,
        output: &str,
        exit: EngramCommandExit,
        exclude_turn_generation: Option<u64>,
        allow_forget_uncarried_running: bool,
    ) -> CodexReportedEndOutcome {
        self.state
            .note_engram_reported_end_with_settlement_excluding(
                session_id,
                key,
                command,
                output,
                exit,
                exclude_turn_generation,
                ReportedEndTargetFilter::ByCommand,
                allow_forget_uncarried_running,
                #[cfg(test)]
                || {},
            )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn codex_reported_end_for_locator(
        &self,
        session_id: &str,
        key: &str,
        command: &str,
        output: &str,
        exit: EngramCommandExit,
        exclude_turn_generation: Option<u64>,
        target_execution_id: Option<&str>,
        target_carried_run_dir_key: Option<&str>,
        locator_key: &str,
        allow_unbound_observation: bool,
        allow_unbound_carried: bool,
        allow_forget_uncarried_running: bool,
    ) -> CodexReportedEndOutcome {
        self.state
            .note_engram_reported_end_with_settlement_excluding(
                session_id,
                key,
                command,
                output,
                exit,
                exclude_turn_generation,
                ReportedEndTargetFilter::ByLocator {
                    execution_id: target_execution_id,
                    carried_run_dir_key: target_carried_run_dir_key,
                    locator_key,
                    allow_unbound_observation,
                    allow_unbound_carried,
                },
                allow_forget_uncarried_running,
                #[cfg(test)]
                || {},
            )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn codex_reported_end_for_unbound_locator(
        &self,
        session_id: &str,
        key: &str,
        command: &str,
        output: &str,
        exit: EngramCommandExit,
        exclude_turn_generation: Option<u64>,
        target_execution_id: Option<&str>,
        locator_key: &str,
        allow_forget_uncarried_running: bool,
    ) -> CodexReportedEndOutcome {
        self.state
            .note_engram_reported_end_with_settlement_excluding(
                session_id,
                key,
                command,
                output,
                exit,
                exclude_turn_generation,
                ReportedEndTargetFilter::ByUnboundLocator {
                    execution_id: target_execution_id,
                    locator_key,
                },
                allow_forget_uncarried_running,
                #[cfg(test)]
                || {},
            )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn codex_reported_end_for_execution(
        &self,
        session_id: &str,
        key: &str,
        command: &str,
        output: &str,
        exit: EngramCommandExit,
        exclude_turn_generation: Option<u64>,
        target_execution_id: Option<&str>,
        allow_forget_uncarried_running: bool,
    ) -> CodexReportedEndOutcome {
        self.state
            .note_engram_reported_end_with_settlement_excluding(
                session_id,
                key,
                command,
                output,
                exit,
                exclude_turn_generation,
                ReportedEndTargetFilter::ByExecution {
                    execution_id: target_execution_id,
                },
                allow_forget_uncarried_running,
                #[cfg(test)]
                || {},
            )
    }

    pub(crate) fn reported_command_matches_observation(
        command: &str,
        row: &TestRunCommandObservation,
    ) -> bool {
        let identity = reported_command_identity(command);
        reported_command_matches_observation(command, &identity, row)
    }

    pub(crate) fn reported_command_matches_carried(
        command: &str,
        carried: &EngramCarriedCheck,
    ) -> bool {
        let identity = reported_command_identity(command);
        reported_command_matches_carried(&identity, carried)
    }

    /// The exit a Claude Bash tool result states.
    pub(crate) fn claude_command_exit(
        is_error: bool,
        interrupted: bool,
        background: bool,
        detail: &str,
    ) -> EngramCommandExit {
        engram_claude_command_exit(is_error, interrupted, background, detail)
    }

    /// The exit an ACP tool update states for `agent`.
    pub(crate) fn acp_command_exit(agent: AcpAgent, update: &Value) -> EngramCommandExit {
        engram_acp_command_exit(agent, update)
    }

    /// The host line for a background gate that was running when the host
    /// went down.
    pub(crate) fn carried_lost_to_restart_line(marker: &EngramCarriedLaunchMarker) -> String {
        engram_carried_lost_to_restart_line(marker)
    }

    /// The lines the holders of a session's carried checks get when a
    /// project settings change ends its claim association.
    pub(crate) fn carried_checks_association_reset_lines(
        record: &SessionRecord,
        why: &str,
    ) -> Vec<String> {
        engram_carried_checks_association_reset_lines(record, why)
    }
}
