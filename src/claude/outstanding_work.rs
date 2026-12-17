// Claude work that outlives its frame: who produced a recorder observation,
// what the session's grant may take from it, and the work a Claude runtime
// has started that may still run and write without any later frame.
//
// Owns: the provenance a Claude frame's observations carry to the Engram
// sink (the runtime and the prompt turn the frame belongs to), the one
// disposition the sink gives an observation under the state lock (credited
// to the session's grant, kept for no grant, or a replaced runtime's), the
// exclusion of the live grant from work its root turn cannot be credited
// with (marked mixed, its open checks fenced), and the runtime-scoped record
// of outstanding work: shell commands, subagent work and background
// launches, registered when a frame starts them, with where each may write,
// and retired only on a correlated end from the runtime that started them (a
// foreground tool result, a background task's terminal notification).
// Nothing else releases it: not a Stop, a runtime replacement or exit, a
// parent's end, an abandoned call, or the session's deletion, which moves it
// to the host. Subagent work is never credited to a grant. While background,
// subagent or orphaned work is outstanding, the session's overlapping grants
// are mixed and its checks fenced, other sessions' checks are fenced where
// that work may write, and each says why: a transcript notice, a line for the
// agent's next prompt, the cause on each refused check, and the requester's
// evaluation notice.
//
// Does not own: which turn a frame belongs to (`turn_ownership.rs`)
// or which root tool use launched a subagent (`frame_router.rs`), the
// handlers that act on an observation (`engram/turn_checks/lifecycle.rs`), the grant's
// begin and its report (`engram_host_adapter.rs`), or turns no prompt owns
// (`runtime_turns.rs`).
//
// New file; nothing was split out of another. It replaces the per-frame
// foreign scope that `runtime_turns.rs` held.

use crate::claude::runtime_turns::{
    push_unassigned_claude_observation, unassigned_claude_observation_text,
    unmediated_claude_turn_hides_observations,
};
use crate::engram::check::{
    EngramShellDialect, engram_check_command_in, engram_observed_focused_launch, engram_path_key,
    engram_worktree_root,
};
use crate::engram::source::EngramBasisPlace;
use crate::engram::turn_checks::ENGRAM_CHECK_CREDIT_LINE_PREFIX;
use crate::engram::turn_checks::{EngramHost, EngramRecorderObservation};
use crate::engram::unadmitted::{
    mark_runtime_observation_source_uncertain, observe_runtime_unadmitted_command,
};
use crate::prompt_queue::human_prompt_turn_is_current;
use crate::session::RuntimeToken;
use crate::state::{AppState, SessionRecord, StateInner};
use crate::test_run::{CheckStartExposure, TestRunCommandOrigin};
use crate::turns::stamp_now;
use crate::wire::{Author, Message};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::Path as FsPath;

/// At most this many outstanding work entries are kept per session; past
/// that, the oldest detail is dropped and the work is kept as unknown, which
/// no later frame can release.
pub(crate) const CLAUDE_OUTSTANDING_WORK_LIMIT: usize = 256;

/// The turn a Claude frame's work belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeWorkOrigin {
    /// The prompt attempt dispatched under this session turn generation.
    Attempt { turn_generation: u64 },
    /// A root frame proven to belong to this adopted runtime turn. Nested
    /// frames need their own parent proof and never inherit this identity.
    Adopted { turn_generation: u64 },
    /// No prompt attempt: a turn no prompt owned, an unresolved turn, no turn,
    /// or a subagent whose task the open attempt did not launch.
    Unattributed,
}

/// Who produced a Claude recorder observation: the runtime that read the
/// frame and the turn the frame belongs to. Fixed before the frame's parser
/// or control step runs, and checked again where the observation is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeObservationProvenance {
    pub(crate) token: RuntimeToken,
    pub(crate) origin: ClaudeWorkOrigin,
}

/// The provenance a recorder gives its observations. `Ambient` is that of a
/// separately fenced Codex adapter and of tests driving a recorder directly.
/// Claude frames and ACP reader events carry their producing runtime and turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum EngramObservationProvenance {
    #[default]
    Ambient,
    Claude(ClaudeObservationProvenance),
    Runtime {
        token: RuntimeToken,
        turn_generation: u64,
    },
}

/// What the sink does with one observation, decided under the state lock in
/// the section that applies it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeObservationDisposition {
    /// The session's own turn: attributed to its grant as ever.
    Current,
    /// A turn no prompt owns is open on the session and hides what the
    /// recorder sees (`runtime_turns.rs`): kept as unassigned and
    /// attributed to no grant. That turn's own transitions mark the grant it
    /// overlaps.
    Unowned,
    /// Work of another turn on the same runtime: kept as unassigned, the
    /// live grant excluded from it, nothing attributed.
    Foreign,
    /// A replaced runtime's: nothing attributed and nothing kept on the
    /// session. Only what proves new activity (a command starting) excludes
    /// the live grant; a buffered result or edit report of the old runtime
    /// does not show that the work ran during the live grant.
    Replaced,
}

/// The disposition of an observation of `provenance` on `record`, now.
pub(crate) fn claude_observation_disposition(
    record: &SessionRecord,
    provenance: &EngramObservationProvenance,
) -> ClaudeObservationDisposition {
    let provenance = match provenance {
        EngramObservationProvenance::Runtime {
            token,
            turn_generation,
        } => {
            return if !record.runtime.matches_runtime_token(token) {
                ClaudeObservationDisposition::Replaced
            } else if *turn_generation != record.active_turn_generation {
                ClaudeObservationDisposition::Foreign
            } else if human_prompt_turn_is_current(record) {
                ClaudeObservationDisposition::Unowned
            } else {
                ClaudeObservationDisposition::Current
            };
        }
        EngramObservationProvenance::Ambient => {
            return if human_prompt_turn_is_current(record)
                || unmediated_claude_turn_hides_observations(record)
            {
                ClaudeObservationDisposition::Unowned
            } else {
                ClaudeObservationDisposition::Current
            };
        }
        EngramObservationProvenance::Claude(provenance) => provenance,
    };
    if !record.runtime.matches_runtime_token(&provenance.token) {
        return ClaudeObservationDisposition::Replaced;
    }
    match provenance.origin {
        ClaudeWorkOrigin::Attempt { turn_generation }
        | ClaudeWorkOrigin::Adopted { turn_generation }
            if turn_generation != record.active_turn_generation =>
        {
            ClaudeObservationDisposition::Foreign
        }
        _ if human_prompt_turn_is_current(record)
            || unmediated_claude_turn_hides_observations(record) =>
        {
            ClaudeObservationDisposition::Unowned
        }
        ClaudeWorkOrigin::Attempt { .. } => ClaudeObservationDisposition::Current,
        ClaudeWorkOrigin::Adopted { .. } | ClaudeWorkOrigin::Unattributed => {
            ClaudeObservationDisposition::Foreign
        }
    }
}

impl ClaudeObservationDisposition {
    /// Whether the live grant must be excluded from the work: it is another
    /// turn's or a replaced runtime's.
    pub(crate) fn excludes_live_grant(self) -> bool {
        matches!(self, Self::Foreign | Self::Replaced)
    }
}

/// Why a check or an evaluation is refused credit for outstanding Claude
/// work: told from the same retained facts that fenced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHazardCause {
    /// The session's own Claude work with no verified completion: the
    /// session's provenance is unresolved, whatever workspace it measures.
    OwnSession,
    /// Another session's Claude work that may write in the workspace.
    OtherSession { session_id: String, name: String },
    /// Work a deleted session left with no verified completion.
    DeletedSession { session_id: String },
}

impl ClaudeHazardCause {
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::OwnSession => "this session's own Claude work (a background or subagent task, \
                 or a command a stopped or replaced runtime started) has no verified completion, \
                 so its later work cannot be told apart from it in any workspace"
                .to_owned(),
            Self::OtherSession { session_id, name } => format!(
                "Claude work of session {name} ({session_id}) may still be writing in this \
                 workspace, with no verified completion"
            ),
            Self::DeletedSession { session_id } => format!(
                "Claude work a deleted session ({session_id}) left may still be writing in this \
                 workspace, with no verified completion"
            ),
        }
    }
}

/// The notice a session gives while its evidence is restricted by Claude
/// work it cannot see end.
fn claude_evidence_restricted_notice(record: &SessionRecord) -> String {
    let work = &record.claude_outstanding;
    let current = record.runtime.runtime_token();
    let hazards = work.hazard_count(
        current.as_ref(),
        record.active_turn_generation,
        record.adopted_claude_turn_generation,
    );
    let orphaned = work.unknown
        || work
            .entries
            .iter()
            .any(|entry| Some(&entry.token) != current.as_ref());
    let what = match (hazards, work.unknown) {
        (0, false) => "Claude work of another turn or runtime ran in this grant's interval, with \
                       no verified completion"
            .to_owned(),
        (count, unknown) => format!(
            "{count} piece{} of background, subagent or orphaned Claude work{} may still be \
             running, with no verified completion",
            if count == 1 { "" } else { "s" },
            if unknown {
                " (and more TermAl could not keep track of)"
            } else {
                ""
            }
        ),
    };
    let orphan = if orphaned {
        " Some of it belongs to a runtime that was stopped or replaced, which can never report \
         its end."
    } else {
        ""
    };
    format!(
        "Evidence restricted for this session (workdir {}): {what}.{orphan} Prompts keep \
         working, but while it lasts this session's tests may pass without earning verification \
         credit, in any workspace, and an acceptance result that needs that credit cannot pass \
         on those runs; a grant that overlaps it keeps its own source report withheld. Other \
         sessions are refused credit only for tests in the workspaces this work may write in. \
         Stopping the session, replacing its runtime, deleting it or starting a fresh session in \
         the same workspace does not show that this work finished. Eligibility returns when \
         Claude reports the work ended. TermAl has no reset for this.",
        record.session.workdir
    )
}

/// The notice a session gives when no Claude work restricts its evidence
/// any more.
fn claude_evidence_released_notice(record: &SessionRecord) -> String {
    format!(
        "Evidence restriction lifted for this session (workdir {}): the Claude work that \
         restricted it has reported its end. Tests run from now on can earn verification credit \
         again; a grant that overlapped that work keeps its source report withheld, and a check \
         refused then stays refused.",
        record.session.workdir
    )
}

/// Activity owned by another turn still fences any checks it may overlap.
/// It cannot become source evidence attributed to the current ordinary turn.
fn claude_exclude_current_turn(record: &mut SessionRecord) {
    for check in &mut record.engram.active_turn_checks {
        if check.open_to_writes() {
            check.overlapped = true;
            check
                .fenced_by_outstanding
                .get_or_insert(ClaudeHazardCause::OwnSession);
        }
    }
    claude_mark_observation_mixed(record);
}

pub(crate) fn claude_mark_observation_mixed(record: &mut SessionRecord) {
    if !mark_runtime_observation_source_uncertain(record) {
        return;
    }
    record.claude_outstanding.notice_due = true;
    push_unassigned_claude_observation(
        record,
        "Outstanding Claude work overlapped this turn's observation interval; source changes are not attributed to the turn and open checks remain fenced.".to_owned(),
    );
}

/// Applies the part of an observation the sink gives a non-current
/// disposition: kept as unassigned when it is the session runtime's, and the
/// live grant excluded from another turn's or a subagent's work, and from a
/// replaced runtime's work only when it shows new activity (a command
/// starting). Under the state lock, in the section that applies the
/// observation.
pub(crate) fn claude_exclude_observation(
    record: &mut SessionRecord,
    disposition: ClaudeObservationDisposition,
    provenance: &EngramObservationProvenance,
    observation: &EngramRecorderObservation<'_>,
) {
    match disposition {
        ClaudeObservationDisposition::Current => {
            observe_runtime_unadmitted_command(record, provenance, observation);
        }
        ClaudeObservationDisposition::Unowned => {
            observe_runtime_unadmitted_command(record, provenance, observation);
            push_unassigned_claude_observation(
                record,
                unassigned_claude_observation_text(observation),
            );
        }
        ClaudeObservationDisposition::Foreign => {
            push_unassigned_claude_observation(
                record,
                unassigned_claude_observation_text(observation),
            );
            claude_exclude_current_turn(record);
        }
        ClaudeObservationDisposition::Replaced => {
            if matches!(
                observation,
                EngramRecorderObservation::CommandStarted { .. }
                    | EngramRecorderObservation::CommandDescribed { .. }
            ) {
                claude_exclude_current_turn(record);
            }
        }
    }
}

/// Adds the worktrees in `more` to `locations`, keeping each once; a
/// worktree TermAl could not name (`None`) stands for any.
fn claude_merge_locations(locations: &mut Vec<Option<String>>, more: &[Option<String>]) {
    for location in more {
        if !locations.contains(location) {
            locations.push(location.clone());
        }
    }
}

/// One piece of outstanding work: a tool call a Claude runtime started that
/// may still run and write, until a correlated end from that runtime arrives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeOutstandingEntry {
    /// The runtime that started it.
    pub(crate) token: RuntimeToken,
    /// Its tool-use id.
    pub(crate) key: String,
    /// The turn that started it.
    pub(crate) origin: ClaudeWorkOrigin,
    /// Launched, or later moved, to run in the background: its tool result
    /// marks only the launch, and its end is a terminal task notification
    /// naming it.
    pub(crate) background: bool,
    /// A subagent started it.
    pub(crate) nested: bool,
    /// It is a top-level call of a recognised simple full gate: by the
    /// interference rule (`engram/turn_checks/claude_interference.rs`) it does not fence
    /// the check and the carried run it launched itself, and fences
    /// everything else.
    pub(crate) self_gate: bool,
    /// Where it may write: the worktrees known when it was registered (the
    /// session's workdir worktree, the grant's named root) and every place
    /// its command was later placed. Only grows while the work is
    /// outstanding; `None` is a worktree TermAl could not name, so any.
    pub(crate) locations: Vec<Option<String>>,
    /// When it was registered on the interference clock
    /// (`engram/turn_checks/claude_interference.rs`): it may have written from then on,
    /// wherever it is later found to run.
    pub(crate) registered_at: u64,
}

impl ClaudeOutstandingEntry {
    /// Whether it restricts the session: background or subagent work, or
    /// work of another runtime or another turn. A root foreground command of
    /// the session's current runtime and turn is not: it is that turn's own,
    /// and the turn's running commands already fence its checks; it is kept
    /// so it survives a Stop or a runtime replacement as an orphan. That turn
    /// is the prompt attempt of `turn_generation`, or the runtime-started
    /// turn adopted at it (`adopted_generation`): an adopted turn's own root
    /// foreground command is its own as well.
    pub(crate) fn is_hazard(
        &self,
        current: Option<&RuntimeToken>,
        turn_generation: u64,
        adopted_generation: Option<u64>,
    ) -> bool {
        let own_turn = self.origin == (ClaudeWorkOrigin::Attempt { turn_generation })
            || (self.origin == (ClaudeWorkOrigin::Adopted { turn_generation })
                && adopted_generation == Some(turn_generation));
        self.background || self.nested || Some(&self.token) != current || !own_turn
    }
}

/// The outstanding work of a session's Claude runtimes, and the notices the
/// session owes about it.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeOutstandingWork {
    pub(crate) entries: VecDeque<ClaudeOutstandingEntry>,
    /// Work past the bound was dropped: it is kept as unknown, and nothing
    /// releases it.
    pub(crate) unknown: bool,
    /// Where the dropped work may write, kept when its detail was dropped.
    pub(crate) unknown_locations: Vec<Option<String>>,
    /// The earliest registration of the dropped work.
    pub(crate) unknown_registered_at: u64,
    /// A restriction newly took effect and the session has not said so yet.
    notice_due: bool,
    /// The session said its evidence is restricted, and has not yet said it
    /// was lifted.
    pub(crate) restricting: bool,
}

impl ClaudeOutstandingWork {
    pub(crate) fn register(&mut self, entry: ClaudeOutstandingEntry) {
        if let Some(known) = self
            .entries
            .iter_mut()
            .find(|known| known.token == entry.token && known.key == entry.key)
        {
            claude_merge_locations(&mut known.locations, &entry.locations);
            return;
        }
        if self.entries.len() >= CLAUDE_OUTSTANDING_WORK_LIMIT
            && let Some(dropped) = self.entries.pop_front()
        {
            self.keep_unknown(&dropped.locations, dropped.registered_at);
        }
        self.entries.push_back(entry);
    }

    /// Keeps work whose detail is gone as unknown: where it may write, and
    /// since when.
    fn keep_unknown(&mut self, locations: &[Option<String>], registered_at: u64) {
        self.unknown_registered_at = if self.unknown {
            self.unknown_registered_at.min(registered_at)
        } else {
            registered_at
        };
        self.unknown = true;
        claude_merge_locations(&mut self.unknown_locations, locations);
    }

    /// The command `key` was placed in `worktrees`: they join where its
    /// entry may write, if it is still outstanding.
    pub(crate) fn place(&mut self, key: &str, worktrees: &[Option<String>]) {
        for entry in self.entries.iter_mut().filter(|entry| entry.key == key) {
            claude_merge_locations(&mut entry.locations, worktrees);
        }
    }

    /// The tool call `key` of the runtime `token` returned its result. A
    /// result that says the call now runs in the background moves it there
    /// first; then a foreground call ended, and a background one only
    /// started. Work a subagent of that call started ends only with its own
    /// result.
    pub(crate) fn tool_result(
        &mut self,
        token: &RuntimeToken,
        key: &str,
        moved_to_background: bool,
    ) {
        if moved_to_background {
            for entry in self
                .entries
                .iter_mut()
                .filter(|entry| entry.token == *token && entry.key == key)
            {
                entry.background = true;
            }
        }
        self.entries
            .retain(|entry| entry.token != *token || entry.key != key || entry.background);
    }

    /// The background work `key` of the runtime `token` reached a terminal
    /// status. Work its subagent started ends only with its own end.
    pub(crate) fn task_ended(&mut self, token: &RuntimeToken, key: &str) {
        self.entries
            .retain(|entry| entry.token != *token || entry.key != key);
    }

    pub(crate) fn holds(&self, key: &str) -> bool {
        self.entries.iter().any(|entry| entry.key == key)
    }

    /// Whether any work may still be running, known or unknown. A grant
    /// beginning now started none of it.
    pub(crate) fn any(&self) -> bool {
        self.unknown || !self.entries.is_empty()
    }

    fn hazard_count(
        &self,
        current: Option<&RuntimeToken>,
        turn_generation: u64,
        adopted_generation: Option<u64>,
    ) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.is_hazard(current, turn_generation, adopted_generation))
            .count()
    }

    /// Whether any work restricts the session's turn `turn_generation` of
    /// the runtime `current` (`ClaudeOutstandingEntry::is_hazard`), or
    /// unknown work does: the current status an agent is told.
    pub(crate) fn restricts(
        &self,
        current: Option<&RuntimeToken>,
        turn_generation: u64,
        adopted_generation: Option<u64>,
    ) -> bool {
        self.unknown
            || self
                .entries
                .iter()
                .any(|entry| entry.is_hazard(current, turn_generation, adopted_generation))
    }

    /// Takes in `other`'s work (a removed session's), keeping what each may
    /// write in; taking the same work twice adds nothing.
    pub(crate) fn absorb(&mut self, other: &ClaudeOutstandingWork) {
        for entry in &other.entries {
            self.register(entry.clone());
        }
        if other.unknown {
            self.keep_unknown(&other.unknown_locations, other.unknown_registered_at);
        }
    }
}

/// Whether Claude work restricts `record`'s current turn now
/// (`ClaudeOutstandingWork::restricts`): the status its notices tell.
pub(crate) fn claude_session_work_restricts(record: &SessionRecord) -> bool {
    record.claude_outstanding.restricts(
        record.runtime.runtime_token().as_ref(),
        record.active_turn_generation,
        record.adopted_claude_turn_generation,
    )
}

/// Outstanding Claude work a removed session left, kept on the host so its
/// interference outlives the session record. Process-local: a host restart
/// forgets it, which is a limitation, not a proof that the work ended.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeOrphanedWork {
    pub(crate) session_id: String,
    pub(crate) work: ClaudeOutstandingWork,
}

impl StateInner {
    /// Keeps `work`, the outstanding Claude work of the session
    /// `session_id` being removed, on the host. Called under the state lock
    /// in the section that removes the session, so no interference query
    /// sees a gap; keeping the same work twice adds nothing.
    pub(crate) fn orphan_claude_work(&mut self, session_id: &str, work: &ClaudeOutstandingWork) {
        if !work.any() {
            return;
        }
        match self
            .claude_orphaned_work
            .iter_mut()
            .find(|orphan| orphan.session_id == session_id)
        {
            Some(orphan) => orphan.work.absorb(work),
            None => self.claude_orphaned_work.push(ClaudeOrphanedWork {
                session_id: session_id.to_owned(),
                work: work.clone(),
            }),
        }
    }

    /// Why the worktree with key `root` is restricted now for checks of the
    /// session at `index` by Claude work of any other session, live or
    /// removed, that may write there: the current status, projected by the
    /// interference rule from the facts its fences use.
    fn claude_work_restricting_worktree(
        &mut self,
        index: Option<usize>,
        root: &str,
    ) -> Option<ClaudeHazardCause> {
        EngramHost::claude_current_restriction(self, index, root)
    }
}

/// What one Claude frame does to the outstanding work: tool calls it starts,
/// tool results it returns, background tasks it reports ended.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeFrameWork {
    /// The frame starts a tool call, registered or not: new activity.
    starts_work: bool,
    /// Key and actual command for each Bash start, in parser order.
    bash: Vec<(String, String)>,
    /// Tool calls to register: key, background, recognised simple full gate.
    pub(crate) started: Vec<(String, bool, bool)>,
    /// Tool results, by tool-use id, with whether the result says the call
    /// now runs in the background.
    pub(crate) results: Vec<(String, bool)>,
    /// Background tasks that reached a terminal status, by tool-use id.
    pub(crate) ended: Vec<(String, bool)>,
}

impl ClaudeFrameWork {
    /// Whether the frame proves tool activity: a tool call or its result.
    fn proves_activity(&self) -> bool {
        self.starts_work || !self.results.is_empty()
    }
}

/// A task notification's status that ends the task.
fn claude_task_status_is_terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "killed" | "stopped" | "cancelled" | "canceled" | "error"
    )
}

/// Whether a tool call may go on running past its turn, or past its
/// runtime: a shell command (its process may outlive both), anything
/// launched in the background, and a subagent's own subagent launch. A
/// top-level subagent launch in the foreground holds its turn open, and the
/// commands its subagent runs are registered themselves.
fn claude_tool_call_may_outlive_its_turn(
    name: Option<&str>,
    nested: bool,
    background: bool,
) -> bool {
    background || name == Some("Bash") || (nested && matches!(name, Some("Task" | "Agent")))
}

/// What `message` does to the outstanding work. A Bash result whose
/// `tool_use_result.backgroundTaskId` names a task says the command runs on
/// in the background (launched there, moved there by a timeout, the user or
/// a turn abort): Claude Code 2.1.285 reports its end as a task notification
/// naming the call.
pub(crate) fn claude_frame_work(message: &Value, nested: bool) -> ClaudeFrameWork {
    let mut work = ClaudeFrameWork::default();
    match message.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            for content in message
                .pointer("/message/content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if content.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                work.starts_work = true;
                let Some(key) = content.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let background = content
                    .pointer("/input/run_in_background")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let name = content.get("name").and_then(Value::as_str);
                if name == Some("Bash")
                    && let Some(line) = content.pointer("/input/command").and_then(Value::as_str)
                {
                    work.bash.push((key.to_owned(), line.to_owned()));
                }
                if claude_tool_call_may_outlive_its_turn(name, nested, background) {
                    let self_gate = !nested
                        && name == Some("Bash")
                        && content
                            .pointer("/input/command")
                            .and_then(Value::as_str)
                            .is_some_and(EngramHost::is_simple_full_launcher_line);
                    work.started.push((key.to_owned(), background, self_gate));
                }
            }
        }
        Some("user") => {
            let moved_to_background = message
                .pointer("/tool_use_result/backgroundTaskId")
                .and_then(Value::as_str)
                .is_some_and(|task| !task.is_empty());
            for content in message
                .pointer("/message/content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if content.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                if let Some(key) = content.get("tool_use_id").and_then(Value::as_str) {
                    work.results.push((key.to_owned(), moved_to_background));
                }
            }
        }
        Some("system")
            if message.get("subtype").and_then(Value::as_str) == Some("task_notification") =>
        {
            let terminal = message
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(claude_task_status_is_terminal);
            if terminal && let Some(key) = message.get("tool_use_id").and_then(Value::as_str) {
                let interrupted =
                    message
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| {
                            matches!(status, "killed" | "stopped" | "cancelled" | "canceled")
                        });
                work.ended.push((key.to_owned(), interrupted));
            }
        }
        _ => {}
    }
    work
}

impl AppState {
    /// Admits one Claude frame before its parser or control step runs: the
    /// work it starts is registered, by the runtime and turn its provenance
    /// names, with where it may write as known now; and the live grant is
    /// excluded first when the frame proves activity of another turn or a
    /// subagent, starts background work, or (for a replaced runtime) starts
    /// anything, so no report built from here on is clean of it. One lock
    /// section.
    pub(crate) fn admit_claude_frame(
        &self,
        session_id: &str,
        provenance: &ClaudeObservationProvenance,
        nested: bool,
        work: &ClaudeFrameWork,
    ) -> Vec<CheckStartExposure> {
        if !work.proves_activity() {
            return Vec::new();
        }
        let observation = EngramObservationProvenance::Claude(provenance.clone());
        let commands = work
            .bash
            .iter()
            .map(|(key, line)| {
                let launcher = engram_check_command_in(line, EngramShellDialect::Bash)
                    .or_else(|| engram_observed_focused_launch(line, &observation))
                    .filter(|cmd| EngramHost::launcher_arguments(cmd).is_some());
                (key, launcher)
            })
            .collect::<Vec<_>>();
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Vec::new();
        };
        let current = inner.sessions[index].runtime.runtime_token();
        let turn_generation = inner.sessions[index].active_turn_generation;
        let adopted_generation = inner.sessions[index].adopted_claude_turn_generation;
        let disposition = claude_observation_disposition(&inner.sessions[index], &observation);
        // Keep exposure from this first observation through preceding tools
        // and transcript updates. Only the recorder can install the check.
        let mut starts = Vec::new();
        if disposition == ClaudeObservationDisposition::Current {
            for (key, launcher) in commands {
                let origin = TestRunCommandOrigin::capture(&inner, index, &observation, key);
                starts.push(origin.track_frame_start(&mut inner, launcher.as_ref()));
            }
        }
        // Work registered or promoted here: what it may overlap is reconciled
        // with it through the interference rule once the registry holds it.
        let mut changed: Vec<String> = Vec::new();
        {
            let record = &mut inner.sessions[index];
            let locations = EngramHost::session_write_locations(record);
            for (key, background, self_gate) in &work.started {
                let entry = ClaudeOutstandingEntry {
                    token: provenance.token.clone(),
                    key: key.clone(),
                    origin: provenance.origin.clone(),
                    background: *background,
                    nested,
                    self_gate: *self_gate,
                    locations: locations.clone(),
                    registered_at: EngramHost::interference_tick(),
                };
                if entry.is_hazard(current.as_ref(), turn_generation, adopted_generation) {
                    changed.push(key.clone());
                }
                record.claude_outstanding.register(entry);
            }
            // A result that says its call runs on in the background moves it
            // there now, before the parser can end its check. It keeps its
            // registration: it may have written since then.
            for (key, moved_to_background) in &work.results {
                if !moved_to_background {
                    continue;
                }
                if let Some(entry) = record
                    .claude_outstanding
                    .entries
                    .iter_mut()
                    .find(|entry| entry.token == provenance.token && entry.key == *key)
                {
                    entry.background = true;
                    changed.push(key.clone());
                }
            }
            // Activity of another turn, or a replaced runtime's new activity,
            // excludes the grant now, whether or not it left work running.
            let excludes = match disposition {
                ClaudeObservationDisposition::Foreign => true,
                ClaudeObservationDisposition::Replaced => work.starts_work,
                ClaudeObservationDisposition::Current | ClaudeObservationDisposition::Unowned => {
                    false
                }
            };
            if excludes {
                claude_exclude_current_turn(record);
            }
        }
        if !changed.is_empty() {
            EngramHost::reconcile_claude_work(&mut inner, index, &changed);
        }
        starts
    }

    /// Settles one Claude frame after its effects were applied: a result
    /// that moves its call to the background does so first, then the tool
    /// results and the terminal task notifications retire what they prove
    /// ended. Only the session's current runtime settles anything: a replaced
    /// runtime's late frame retires no entry. One lock section.
    pub(crate) fn settle_claude_frame(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        work: &ClaudeFrameWork,
    ) {
        if work.results.is_empty() && work.ended.is_empty() {
            return;
        }
        // Freeze the declared artifact outside StateInner before retiring the
        // original task. Its reservation owns the turn, even after a later
        // prompt; the notification supplies completion, not a verdict.
        for (key, interrupted) in &work.ended {
            self.end_native_declared_task(session_id, token, key, *interrupted);
            self.end_observed_declared_task(session_id, token, key, *interrupted);
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        let record = &mut inner.sessions[index];
        if !record.runtime.matches_runtime_token(token) {
            return;
        }
        for (key, moved_to_background) in &work.results {
            record
                .claude_outstanding
                .tool_result(token, key, *moved_to_background);
        }
        // A task can finish after its originating prompt. Match its original
        // runtime/tool identity, without borrowing the current turn's identity.
        // The notice proves completion, not a test verdict or launcher result.
        let provenance = EngramObservationProvenance::Claude(ClaudeObservationProvenance {
            token: token.clone(),
            origin: ClaudeWorkOrigin::Unattributed,
        });
        for (key, _) in &work.ended {
            for id in Self::pending_launcher_outputs_locked(&inner, index, &provenance, key) {
                inner.sessions[index].pending_launcher_outputs.remove(&id);
            }
            inner.sessions[index]
                .claude_outstanding
                .task_ended(token, key);
            self.observe_test_command_end_locked(
                &mut inner,
                session_id,
                &provenance,
                key,
                None,
                Some("Claude reported this task ended without a test verdict or exit code."),
            );
        }
    }

    /// Gives the notices the session owes about its evidence: a transcript
    /// notice and a line for the agent's next prompt when a restriction newly
    /// took effect and was not yet told, and the same when it lifts because
    /// no work restricts the session any more. Each is told once; the earlier
    /// ones stay in the transcript. Only for the session's current runtime
    /// `token`.
    pub(crate) fn give_claude_evidence_notices(&self, session_id: &str, token: &RuntimeToken) {
        let notice = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let record = &mut inner.sessions[index];
            if !record.runtime.matches_runtime_token(token) {
                return;
            }
            let restricted = record.claude_outstanding.restricting;
            let due = std::mem::take(&mut record.claude_outstanding.notice_due);
            let notice = if !restricted && due && claude_session_work_restricts(record) {
                record.claude_outstanding.restricting = true;
                Some(claude_evidence_restricted_notice(record))
            } else if restricted && !claude_session_work_restricts(record) {
                record.claude_outstanding.restricting = false;
                Some(claude_evidence_released_notice(record))
            } else {
                None
            };
            if let Some(notice) = &notice {
                record.engram.set_pending_source_root_line(format!(
                    "{ENGRAM_CHECK_CREDIT_LINE_PREFIX} {notice}"
                ));
                eprintln!("engram> session={session_id} {notice}");
            }
            notice
        };
        if let Some(notice) = notice
            && let Err(err) = self.push_message(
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
            )
        {
            eprintln!(
                "runtime state warning> failed to record the evidence notice of session \
                 `{session_id}`: {err:#}"
            );
        }
    }

    /// The evidence restriction an acceptance evaluation requested by
    /// `session_id` and measured at `place` is under, for the requester's
    /// notice: its own unresolved Claude work, or another session's (live
    /// or deleted) that may write in the measured workspace. Tests run while
    /// it lasts earn no credit, so an evaluation that needs that credit
    /// cannot pass on them.
    pub(crate) fn claude_evidence_restriction_notice(
        &self,
        session_id: &str,
        place: &EngramBasisPlace,
    ) -> Option<String> {
        // The measured worktree, resolved off the lock.
        let root = match place {
            EngramBasisPlace::Workdir(workdir) => engram_worktree_root(FsPath::new(workdir)),
            EngramBasisPlace::Named { root, .. } => engram_path_key(FsPath::new(root)),
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session_id);
        if let Some(index) = index
            && claude_session_work_restricts(&inner.sessions[index])
        {
            return Some(claude_evidence_restricted_notice(&inner.sessions[index]));
        }
        inner
            .claude_work_restricting_worktree(index, &root)
            .map(|cause| {
                format!(
                    "Evidence restricted in {root}: {}. Tests run there while it lasts may pass \
                     without earning verification credit, so an acceptance result that needs \
                     that credit cannot pass on those runs. Stopping or deleting that session, or \
                     starting a fresh one in the same workspace, does not show that the work \
                     finished; TermAl has no reset for this.",
                    cause.describe()
                )
            })
    }
}
