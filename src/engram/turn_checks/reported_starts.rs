// Bounded per-session memory of commands whose start was reported with an
// explicit non-empty provider ID, retained across abandon, running-command
// eviction, and turn boundaries to avoid classifying their later completion as
// `EngramWriterAct::UnreportedCommand` and to bound/reconcile late write
// placement for still-unsettled starts.
//
// Never grants check credit, never closes a check, never alters
// `running_command_keys`, and never removes entries from
// `running_command_worktrees` (it may only add retained-placement derived
// worktrees to active tracking and live overlap fencing for a fully confirmed
// same-entry live continuation). Never matches ID-less fallback commands,
// missing/empty IDs, colliding/reused IDs, different commands,
// evicted/unproven executions, or foreign sessions/providers/runtimes.

use crate::claude::{ClaudeWorkOrigin, EngramObservationProvenance};
use crate::engram::turn_checks::write_places::EngramCommandPlaces;
use crate::session::RuntimeToken;
use crate::state::SessionRecord;
use crate::wire::Agent;
use std::collections::{HashMap, VecDeque};

/// Bounded per-session history of explicit-ID reported command starts.
/// Strictly larger than `ENGRAM_RUNNING_COMMAND_LIMIT` (64) so commands evicted
/// from `running_command_worktrees` remain recognized while keeping per-session
/// memory bounded during long turns.
pub(crate) const ENGRAM_REPORTED_COMMAND_START_LIMIT: usize = 512;

/// Bounded number of distinct `(provider, runtime)` eviction scopes tracked per
/// session before falling back to a conservative overflow watermark.
pub(crate) const ENGRAM_REPORTED_START_EVICTION_SCOPE_LIMIT: usize = 64;

/// Bounded number of canonical protected worktrees and start-place directories
/// retained per unsettled reported command start before falling back
/// conservatively.
pub(crate) const ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT: usize = 16;

/// Returns `Some(id)` only when the provider supplied a real non-empty explicit
/// ID matching `key`. Never derives an ID from command text.
pub(crate) fn explicit_command_id<'a>(
    key: &'a str,
    explicit_id: Option<&'a str>,
) -> Option<&'a str> {
    explicit_id.filter(|id| !id.trim().is_empty() && *id == key)
}

/// Resolves the producing runtime token for a command start/abandon/end event.
/// Never falls back to the session's currently attached runtime so an in-flight
/// `Ambient` event from an exited runtime can never be attributed to a
/// replacement runtime.
fn reported_start_runtime_token(
    provenance: &EngramObservationProvenance,
    producing_runtime: Option<&RuntimeToken>,
) -> Option<RuntimeToken> {
    match provenance {
        EngramObservationProvenance::Runtime { token, .. } => Some(token.clone()),
        EngramObservationProvenance::Claude(origin) => Some(origin.token.clone()),
        EngramObservationProvenance::Ambient => producing_runtime.cloned(),
    }
}

/// Returns whether a start/abandon/end event has valid runtime attribution for
/// reported-start tracking. A tokenless `Ambient` event while a real runtime is
/// attached cannot prove which runtime produced it and fails closed.
fn reported_start_runtime_is_attributed(
    record: &SessionRecord,
    reported_runtime: Option<&RuntimeToken>,
) -> bool {
    reported_runtime.is_some() || record.runtime.runtime_token().is_none()
}

/// Resolves the turn generation for recording a start entry (used for same-turn
/// ACP progress matching and eviction watermarks).
fn reported_start_turn_generation(
    record: &SessionRecord,
    provenance: &EngramObservationProvenance,
) -> u64 {
    match provenance {
        EngramObservationProvenance::Ambient => record.active_turn_generation,
        EngramObservationProvenance::Runtime {
            turn_generation, ..
        } => *turn_generation,
        EngramObservationProvenance::Claude(origin) => match origin.origin {
            ClaudeWorkOrigin::Attempt { turn_generation }
            | ClaudeWorkOrigin::Adopted { turn_generation } => turn_generation,
            ClaudeWorkOrigin::Unattributed => record.active_turn_generation,
        },
    }
}

/// Returns the execution-proven turn generation for cross-turn and
/// post-eviction matching.
/// Only Codex `Runtime` provenance carries wire/execution-proven turn identity
/// (set only when a completion matches an active non-provisional wire `turnId`
/// or proven current-generation ownership). ACP and Claude frames carry the
/// turn open when the frame is received rather than proving which turn executed
/// the command, so they return `None`.
fn provenance_turn_generation(
    provider: Agent,
    provenance: &EngramObservationProvenance,
) -> Option<u64> {
    if provider != Agent::Codex {
        return None;
    }
    match provenance {
        EngramObservationProvenance::Runtime {
            turn_generation, ..
        } => Some(*turn_generation),
        EngramObservationProvenance::Ambient | EngramObservationProvenance::Claude(_) => None,
    }
}

/// Unified provider, runtime, and turn-generation attribution for all
/// reported-start lifecycle events (start, description, finish, abandon).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReportedStartAttribution {
    pub(crate) provider: Agent,
    pub(crate) runtime: Option<RuntimeToken>,
    pub(crate) turn_generation: u64,
    pub(crate) completion_turn_generation: Option<u64>,
}

impl ReportedStartAttribution {
    /// Resolves attribution for a reported-start lifecycle event, returning
    /// `None` when a tokenless `Ambient` event arrives while a concrete
    /// runtime is attached to the session. Callers must ensure the fallback
    /// `provenance` only carries `EngramObservationProvenance::Runtime` on
    /// wire/execution-proven turn-owning paths so `completion_turn_generation`
    /// never weakens the execution-proof guard.
    pub(crate) fn resolve(
        record: &SessionRecord,
        provenance: &EngramObservationProvenance,
        reported_start_provenance: Option<&EngramObservationProvenance>,
        producing_runtime: Option<&RuntimeToken>,
    ) -> Option<Self> {
        let start_provenance = reported_start_provenance.unwrap_or(provenance);
        let runtime = reported_start_runtime_token(start_provenance, producing_runtime);
        if !reported_start_runtime_is_attributed(record, runtime.as_ref()) {
            return None;
        }
        let provider = record.session.agent;
        Some(Self {
            provider,
            runtime,
            turn_generation: reported_start_turn_generation(record, start_provenance),
            completion_turn_generation: provenance_turn_generation(provider, start_provenance),
        })
    }
}

fn non_blank_command(command: Option<&str>) -> Option<&str> {
    command.filter(|cmd| !cmd.trim().is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReportedStartRuntimeScope {
    provider: &'static str,
    runtime: RuntimeToken,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReportedCommandStartKey {
    provider: &'static str,
    runtime: Option<RuntimeToken>,
    explicit_id: String,
}

fn provider_key(provider: Agent) -> &'static str {
    provider.name()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportedCommandStartPhase {
    /// Started in the current turn and still tracked unambiguously.
    Open,
    /// Explicitly abandoned (`note_engram_command_abandoned`).
    Abandoned,
    /// Started in an earlier turn (`engram_note_turn_started`).
    PriorTurn,
    /// Already matched by one terminal completion; retained so a later
    /// completion or uncertain ID reuse fails closed rather than reusing it.
    Settled,
    /// Colliding or ambiguously reused explicit ID; never matches after key
    /// loss.
    Ambiguous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorktreeOwnership {
    /// This entry currently exclusively owns its raw key in
    /// `running_command_worktrees`.
    LiveOwner,
    /// This entry lost its slot in `running_command_worktrees` solely via
    /// ordinary 64-entry worktree eviction (`note_worktree_evicted`) while
    /// still `Open`.
    WorktreeEvicted,
    /// This entry does not own a live worktree key and was not merely
    /// worktree-evicted (e.g. abandoned, settled, prior-turn dropped,
    /// ambiguous, or displaced by another live-key owner).
    Inactive,
}

fn bound_start_places(places: EngramCommandPlaces) -> EngramCommandPlaces {
    if places.directories.len() <= ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT {
        return places;
    }
    EngramCommandPlaces {
        directories: vec![None],
        anywhere: true,
        shell_lost: true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RetainedLatePlacementInput {
    pub(crate) workdir: String,
    pub(crate) places: Option<EngramCommandPlaces>,
    pub(crate) commands: Vec<Option<String>>,
    pub(crate) known_worktrees: Vec<Option<String>>,
    pub(crate) restored_unplaced: bool,
    pub(crate) overflowed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RetainedLatePlacementContext {
    pub(crate) command: Option<String>,
    pub(crate) start_workdir: String,
    pub(crate) last_known_places: EngramCommandPlaces,
    pub(crate) protected_worktrees: Vec<Option<String>>,
    pub(crate) protected_unplaced: bool,
    pub(crate) protected_worktrees_overflowed: bool,
    pub(crate) late_placement_commands: Vec<String>,
    pub(crate) late_placement_commands_overflowed: bool,
}

impl RetainedLatePlacementContext {
    /// Placement input for confirming reinstatement of a `WorktreeEvicted` ACP
    /// execution: restores every already-known worktree (plus overflow/unplaced
    /// uncertainty) together with any new `cwd` or command evidence from this
    /// frame, without requiring a new `cwd` or command change.
    pub(crate) fn reinstatement_placement_input(
        self,
        cwd: Option<&str>,
        ran: Option<&str>,
        session_workdir: &str,
    ) -> RetainedLatePlacementInput {
        let known_worktrees = self.protected_worktrees.clone();
        let restored_unplaced = self.protected_unplaced;
        let retention_overflowed =
            self.protected_worktrees_overflowed || self.late_placement_commands_overflowed;
        let resolved_workdir = if self.start_workdir.is_empty() {
            session_workdir.to_owned()
        } else {
            self.start_workdir.clone()
        };
        if let Some(mut late) = self.late_placement_input(cwd, ran, session_workdir) {
            late.known_worktrees = known_worktrees;
            late.restored_unplaced = restored_unplaced;
            late.overflowed |= retention_overflowed;
            return late;
        }
        RetainedLatePlacementInput {
            workdir: resolved_workdir,
            places: None,
            commands: Vec::new(),
            known_worktrees,
            restored_unplaced,
            overflowed: retention_overflowed,
        }
    }

    pub(crate) fn late_placement_input(
        self,
        cwd: Option<&str>,
        ran: Option<&str>,
        session_workdir: &str,
    ) -> Option<RetainedLatePlacementInput> {
        let late_cwd = cwd.filter(|dir| !dir.trim().is_empty());
        let late_ran = ran.filter(|cmd| !cmd.trim().is_empty());
        let resolved_workdir = if self.start_workdir.is_empty() {
            session_workdir.to_owned()
        } else {
            self.start_workdir
        };
        if let Some(explicit_cwd) = late_cwd {
            // Explicit new cwd evidence: resolve against the new cwd using the
            // late command line when supplied, or all retained start/late
            // placement command lines when the frame omits command text so
            // split `ran`-then-`cwd` ACP updates still resolve command-derived
            // paths (e.g. `cd child && ...`).
            let mut commands = Vec::new();
            let mut overflowed = false;
            if let Some(cmd) = late_ran {
                commands.push(Some(cmd.to_owned()));
            } else {
                if let Some(cmd) = self.command {
                    commands.push(Some(cmd));
                }
                for cmd in self.late_placement_commands {
                    commands.push(Some(cmd));
                }
                if commands.is_empty() {
                    commands.push(None);
                }
                overflowed = self.late_placement_commands_overflowed;
            }
            return Some(RetainedLatePlacementInput {
                workdir: resolved_workdir,
                places: Some(EngramCommandPlaces::at(vec![Some(explicit_cwd.to_owned())])),
                commands,
                known_worktrees: Vec::new(),
                restored_unplaced: false,
                overflowed,
            });
        }
        if let Some(new_ran) = late_ran
            && Some(new_ran) != self.command.as_deref()
            && !self
                .late_placement_commands
                .iter()
                .any(|seen| seen == new_ran)
        {
            // New command line with no explicit cwd: resolve relative to the
            // execution's own last known placement inputs rather than reading
            // a later unrelated shell directory.
            return Some(RetainedLatePlacementInput {
                workdir: resolved_workdir,
                places: Some(self.last_known_places),
                commands: vec![Some(new_ran.to_owned())],
                known_worktrees: Vec::new(),
                restored_unplaced: false,
                overflowed: false,
            });
        }
        None
    }
}

/// Bounded per-entry write-placement state kept only while a reported start is
/// unsettled and dropped immediately on `Settled` or `Ambiguous`.
///
/// Contract:
/// - `protected_worktrees` records canonical worktrees already fenced when the
///   command started or on an earlier placement so late frames naming covered
///   locations do not create false fences.
/// - `protected_worktrees`, `last_known_places.directories`, and
///   `late_placement_commands` are each capped at
///   `ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT`; overflow fails
///   conservatively (uncapped worktrees re-fence on late frames, and overflowed
///   late command evidence adds an unplaced marker).
/// - `last_known_places` starts from the command's initial placement inputs and
///   updates when a live or late frame supplies an explicit non-blank `cwd`.
/// - `late_placement_commands` carries post-live-key command text solely for
///   subsequent late `cwd` placement resolution and never alters
///   `ReportedCommandStartRecord::command` matching identity.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RetainedStartPlacement {
    start_workdir: String,
    last_known_places: EngramCommandPlaces,
    protected_worktrees: Vec<Option<String>>,
    protected_unplaced: bool,
    protected_worktrees_overflowed: bool,
    late_placement_commands: Vec<String>,
    late_placement_commands_overflowed: bool,
}

impl RetainedStartPlacement {
    fn new(start_workdir: Option<&str>, start_places: Option<EngramCommandPlaces>) -> Self {
        Self {
            start_workdir: start_workdir.unwrap_or_default().to_owned(),
            last_known_places: start_places
                .map(bound_start_places)
                .unwrap_or_else(|| EngramCommandPlaces::at(vec![None])),
            protected_worktrees: Vec::new(),
            protected_unplaced: false,
            protected_worktrees_overflowed: false,
            late_placement_commands: Vec::new(),
            late_placement_commands_overflowed: false,
        }
    }

    fn record_protected_writes(
        &mut self,
        worktrees: &[Option<String>],
        unplaced: bool,
        cwd: Option<&str>,
    ) {
        if !self.protected_worktrees_overflowed {
            for worktree in worktrees {
                if worktree.is_none() || self.protected_worktrees.contains(worktree) {
                    continue;
                }
                if self.protected_worktrees.len() < ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT {
                    self.protected_worktrees.push(worktree.clone());
                } else {
                    self.protected_worktrees_overflowed = true;
                    break;
                }
            }
        }
        self.protected_unplaced |= unplaced;
        if let Some(cwd) = cwd.filter(|cwd| !cwd.trim().is_empty()) {
            self.last_known_places = EngramCommandPlaces::at(vec![Some(cwd.to_owned())]);
        }
    }

    fn record_late_placement_command(&mut self, command: &str) {
        if self.late_placement_commands_overflowed
            || self
                .late_placement_commands
                .iter()
                .any(|seen| seen == command)
        {
            return;
        }
        if self.late_placement_commands.len() < ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT {
            self.late_placement_commands.push(command.to_owned());
        } else {
            self.late_placement_commands_overflowed = true;
        }
    }

    fn record_last_known_cwd(&mut self, cwd: &str) {
        if !cwd.trim().is_empty() {
            self.last_known_places = EngramCommandPlaces::at(vec![Some(cwd.to_owned())]);
        }
    }

    fn uncovered_writes(
        &self,
        worktrees: &[Option<String>],
        unplaced: bool,
    ) -> (Vec<Option<String>>, bool) {
        // Any worktree beyond the retained cap was not stored, so checking
        // membership against the bounded set treats overflowed locations
        // conservatively as uncovered.
        let uncovered_worktrees = worktrees
            .iter()
            .filter(|worktree| !self.protected_worktrees.contains(worktree))
            .cloned()
            .collect();
        let uncovered_unplaced = unplaced && !self.protected_unplaced;
        (uncovered_worktrees, uncovered_unplaced)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReportedCommandStartRecord {
    phase: ReportedCommandStartPhase,
    turn_generation: u64,
    max_turn_generation: u64,
    command: Option<String>,
    execution_id: Option<String>,
    worktree_ownership: WorktreeOwnership,
    require_explicit_command_match: bool,
    placement: Option<RetainedStartPlacement>,
}

impl ReportedCommandStartRecord {
    fn is_unsettled(&self) -> bool {
        matches!(
            self.phase,
            ReportedCommandStartPhase::Open
                | ReportedCommandStartPhase::Abandoned
                | ReportedCommandStartPhase::PriorTurn
        )
    }

    fn mark_settled(&mut self) {
        self.phase = ReportedCommandStartPhase::Settled;
        self.worktree_ownership = WorktreeOwnership::Inactive;
        self.placement = None;
    }

    fn mark_ambiguous(&mut self) {
        self.phase = ReportedCommandStartPhase::Ambiguous;
        self.worktree_ownership = WorktreeOwnership::Inactive;
        self.placement = None;
    }

    fn command_matches_record(&self, ended: Option<&str>) -> bool {
        match (self.command.as_deref(), ended) {
            (Some(started), Some(ended)) => started == ended,
            (Some(_), None) | (None, _) => !self.require_explicit_command_match,
        }
    }

    /// Shared invariant for same-turn continuation events (statusless
    /// descriptions and ACP `pending` -> `in_progress` updates). Losing a slot
    /// in the 64-entry `running_command_worktrees` list does not end the call
    /// or prove identity: require an unambiguous `Open` entry in the same turn
    /// generation whose worktree state is either still live or strictly
    /// `WorktreeEvicted` with no foreign live owner currently holding the key.
    fn allows_same_turn_continuation(
        &self,
        turn_generation: u64,
        still_live_in_worktrees: bool,
    ) -> bool {
        if self.phase != ReportedCommandStartPhase::Open || self.turn_generation != turn_generation
        {
            return false;
        }
        match self.worktree_ownership {
            WorktreeOwnership::LiveOwner => still_live_in_worktrees,
            WorktreeOwnership::WorktreeEvicted => !still_live_in_worktrees,
            WorktreeOwnership::Inactive => false,
        }
    }

    fn record_protected_writes(
        &mut self,
        worktrees: &[Option<String>],
        unplaced: bool,
        cwd: Option<&str>,
    ) {
        if let Some(placement) = self.placement.as_mut() {
            placement.record_protected_writes(worktrees, unplaced, cwd);
        }
    }

    fn record_late_placement_evidence(&mut self, command: Option<&str>, cwd: Option<&str>) {
        if let Some(command) = command
            && self.command.as_deref() != Some(command)
            && let Some(placement) = self.placement.as_mut()
        {
            placement.record_late_placement_command(command);
        }
        if let Some(cwd) = cwd
            && let Some(placement) = self.placement.as_mut()
        {
            placement.record_last_known_cwd(cwd);
        }
    }

    fn uncovered_writes(
        &self,
        worktrees: &[Option<String>],
        unplaced: bool,
    ) -> (Vec<Option<String>>, bool) {
        match self.placement.as_ref() {
            Some(placement) => placement.uncovered_writes(worktrees, unplaced),
            None => (worktrees.to_vec(), unplaced),
        }
    }

    fn execution_proof_allows(
        &self,
        max_evicted_turn_generation: Option<u64>,
        completion_turn_generation: Option<u64>,
    ) -> bool {
        if let Some(c_gen) = completion_turn_generation
            && c_gen != self.turn_generation
        {
            return false;
        }
        if let Some(max_evicted) = max_evicted_turn_generation {
            // Once history eviction has dropped earlier settled entries for
            // this runtime scope (or overflowed the scope table), the bounded
            // map alone can no longer rule out ID reuse. Require proof that
            // this completion belongs to a post-eviction turn generation
            // matching the retained start.
            return self.turn_generation > max_evicted
                && completion_turn_generation == Some(self.turn_generation);
        }
        true
    }
}

#[derive(Clone, Debug, Default)]
struct SessionReportedStarts {
    entries: HashMap<ReportedCommandStartKey, ReportedCommandStartRecord>,
    order: VecDeque<ReportedCommandStartKey>,
    /// Per-(provider, runtime) max evicted turn generation for attributed
    /// runtimes, bounded by `ENGRAM_REPORTED_START_EVICTION_SCOPE_LIMIT`.
    evicted_runtime_generations: HashMap<ReportedStartRuntimeScope, u64>,
    /// Conservative overflow watermark used for any attributed scope not
    /// explicitly stored in `evicted_runtime_generations` once the scope map
    /// reaches capacity, so an unknown runtime is never treated as fresh.
    overflow_evicted_turn_generation: Option<u64>,
    /// Conservative watermark for evicted entries with `runtime: None`.
    unattributed_evicted_turn_generation: Option<u64>,
}

impl SessionReportedStarts {
    fn record_eviction(&mut self, key: &ReportedCommandStartKey, evicted_generation: u64) {
        let Some(runtime) = key.runtime.as_ref() else {
            self.unattributed_evicted_turn_generation = Some(
                self.unattributed_evicted_turn_generation
                    .map_or(evicted_generation, |prev| prev.max(evicted_generation)),
            );
            return;
        };
        let scope = ReportedStartRuntimeScope {
            provider: key.provider,
            runtime: runtime.clone(),
        };
        if let Some(existing) = self.evicted_runtime_generations.get_mut(&scope) {
            *existing = (*existing).max(evicted_generation);
        } else if self.evicted_runtime_generations.len()
            < ENGRAM_REPORTED_START_EVICTION_SCOPE_LIMIT
        {
            self.evicted_runtime_generations
                .insert(scope, evicted_generation);
        } else {
            self.overflow_evicted_turn_generation = Some(
                self.overflow_evicted_turn_generation
                    .map_or(evicted_generation, |prev| prev.max(evicted_generation)),
            );
        }
    }

    fn max_evicted_turn_generation_for(
        &self,
        provider: &'static str,
        runtime: Option<&RuntimeToken>,
    ) -> Option<u64> {
        if let Some(runtime) = runtime {
            let scope = ReportedStartRuntimeScope {
                provider,
                runtime: runtime.clone(),
            };
            return self
                .evicted_runtime_generations
                .get(&scope)
                .copied()
                .or(self.overflow_evicted_turn_generation);
        }
        // Uncertain/tokenless runtime lookup fails closed against any eviction
        // seen in the session.
        self.evicted_runtime_generations
            .values()
            .copied()
            .chain(self.overflow_evicted_turn_generation)
            .chain(self.unattributed_evicted_turn_generation)
            .max()
    }
    fn clear_other_worktree_owners(
        &mut self,
        raw_key: &str,
        keep: Option<&ReportedCommandStartKey>,
    ) {
        for (entry_key, record) in &mut self.entries {
            if entry_key.explicit_id == raw_key
                && keep != Some(entry_key)
                && record.worktree_ownership != WorktreeOwnership::Inactive
            {
                record.worktree_ownership = WorktreeOwnership::Inactive;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn note_start(
        &mut self,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        ran: Option<&str>,
        still_live_in_worktrees: bool,
        is_acp_progress_update: bool,
        execution_id: Option<String>,
        protected_worktrees: Vec<Option<String>>,
        protected_unplaced: bool,
        reported_cwd: Option<&str>,
        start_workdir: Option<&str>,
        start_places: Option<EngramCommandPlaces>,
    ) {
        let ran = non_blank_command(ran);
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime,
            explicit_id: explicit_id.to_owned(),
        };
        self.clear_other_worktree_owners(explicit_id, Some(&key));
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.max_turn_generation = existing.max_turn_generation.max(turn_generation);
            if existing.allows_same_turn_continuation(turn_generation, still_live_in_worktrees)
                && is_acp_progress_update
                && provider.acp_runtime().is_some()
                && existing.command_matches_record(ran)
            {
                // Legitimate ACP `tool_call_update` (`pending` -> `in_progress`)
                // for the same still-open in-turn tool call. Caller has already
                // placed `key` into `running_command_worktrees`, so live
                // ownership is restored together with actual worktree placement.
                if existing.command.is_none()
                    && let Some(ran) = ran
                {
                    existing.command = Some(ran.to_owned());
                }
                existing.record_protected_writes(
                    &protected_worktrees,
                    protected_unplaced,
                    reported_cwd,
                );
                existing.worktree_ownership = WorktreeOwnership::LiveOwner;
            } else {
                existing.mark_ambiguous();
            }
            return;
        }
        while self.entries.len() >= ENGRAM_REPORTED_COMMAND_START_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.record_eviction(&oldest, evicted.max_turn_generation);
            }
        }
        let mut placement = RetainedStartPlacement::new(start_workdir, start_places);
        placement.record_protected_writes(&protected_worktrees, protected_unplaced, reported_cwd);
        let record = ReportedCommandStartRecord {
            phase: ReportedCommandStartPhase::Open,
            turn_generation,
            max_turn_generation: turn_generation,
            command: ran.map(str::to_owned),
            execution_id,
            worktree_ownership: WorktreeOwnership::LiveOwner,
            require_explicit_command_match: false,
            placement: Some(placement),
        };
        self.entries.insert(key.clone(), record);
        self.order.push_back(key);
    }

    fn has_entry(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> bool {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries.contains_key(&key)
    }

    fn has_entry_or_evicted_history(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> bool {
        let provider_name = provider_key(provider);
        let key = ReportedCommandStartKey {
            provider: provider_name,
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries.contains_key(&key)
            || self
                .max_evicted_turn_generation_for(provider_name, runtime)
                .is_some()
    }

    #[allow(clippy::too_many_arguments)]
    fn mark_evicted_or_reused_unsettled_ambiguous_if_proved(
        &mut self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        is_acp_progress_update: bool,
    ) {
        let provider_name = provider_key(provider);
        let max_evicted = self.max_evicted_turn_generation_for(provider_name, runtime);
        let key = ReportedCommandStartKey {
            provider: provider_name,
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        let Some(existing) = self.entries.get_mut(&key) else {
            return;
        };
        if !existing.is_unsettled()
            || existing.turn_generation > turn_generation
            || !existing.execution_proof_allows(max_evicted, completion_turn_generation)
        {
            return;
        }
        if !is_acp_progress_update
            || (existing.phase == ReportedCommandStartPhase::Open
                && existing.turn_generation == turn_generation)
        {
            existing.max_turn_generation = existing.max_turn_generation.max(turn_generation);
            existing.mark_ambiguous();
        }
    }

    fn continuation_proof_allows(
        &self,
        record: &ReportedCommandStartRecord,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
    ) -> bool {
        if !record.allows_same_turn_continuation(turn_generation, still_live_in_worktrees) {
            return false;
        }
        if still_live_in_worktrees {
            return true;
        }
        let max_evicted = self.max_evicted_turn_generation_for(provider_key(provider), runtime);
        record.execution_proof_allows(max_evicted, completion_turn_generation)
    }

    fn has_unsettled_entry(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> bool {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries
            .get(&key)
            .is_some_and(ReportedCommandStartRecord::is_unsettled)
    }

    #[allow(clippy::too_many_arguments)]
    fn unsettled_entry_matches_command(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        command: Option<&str>,
        completion_turn_generation: Option<u64>,
    ) -> Option<bool> {
        let provider_name = provider_key(provider);
        let max_evicted = self.max_evicted_turn_generation_for(provider_name, runtime);
        let key = ReportedCommandStartKey {
            provider: provider_name,
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        let command = non_blank_command(command);
        self.entries
            .get(&key)
            .filter(|record| record.is_unsettled())
            .map(|record| {
                record.command_matches_record(command)
                    && record.execution_proof_allows(max_evicted, completion_turn_generation)
            })
    }

    fn unsettled_late_placement_context(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> Option<RetainedLatePlacementContext> {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries
            .get(&key)
            .filter(|record| record.is_unsettled())
            .and_then(|record| {
                let placement = record.placement.as_ref()?;
                Some(RetainedLatePlacementContext {
                    command: record.command.clone(),
                    start_workdir: placement.start_workdir.clone(),
                    last_known_places: placement.last_known_places.clone(),
                    protected_worktrees: placement.protected_worktrees.clone(),
                    protected_unplaced: placement.protected_unplaced,
                    protected_worktrees_overflowed: placement.protected_worktrees_overflowed,
                    late_placement_commands: placement.late_placement_commands.clone(),
                    late_placement_commands_overflowed: placement
                        .late_placement_commands_overflowed,
                })
            })
    }

    fn uncovered_write_worktrees(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        worktrees: &[Option<String>],
        unplaced: bool,
    ) -> Option<(Vec<Option<String>>, bool)> {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries
            .get(&key)
            .filter(|record| record.is_unsettled())
            .map(|record| record.uncovered_writes(worktrees, unplaced))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_protected_write_worktrees(
        &mut self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        worktrees: &[Option<String>],
        unplaced: bool,
        cwd: Option<&str>,
    ) {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        if let Some(record) = self.entries.get_mut(&key)
            && record.is_unsettled()
        {
            record.record_protected_writes(worktrees, unplaced, cwd);
        }
    }

    fn record_late_placement_evidence(
        &mut self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        command: Option<&str>,
        cwd: Option<&str>,
    ) {
        let command = non_blank_command(command);
        let cwd = cwd.filter(|dir| !dir.trim().is_empty());
        if command.is_none() && cwd.is_none() {
            return;
        }
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        if let Some(record) = self.entries.get_mut(&key)
            && record.is_unsettled()
        {
            record.record_late_placement_evidence(command, cwd);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn has_open_continuation_start(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
    ) -> bool {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries.get(&key).is_some_and(|existing| {
            self.continuation_proof_allows(
                existing,
                provider,
                runtime,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn live_entry_allows_placement_update(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: Option<&str>,
    ) -> bool {
        let ran = non_blank_command(ran);
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries.get(&key).is_some_and(|existing| {
            self.continuation_proof_allows(
                existing,
                provider,
                runtime,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
            ) && existing.command_matches_record(ran)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn open_acp_progress_continuation_identity(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: Option<&str>,
    ) -> Option<(Option<String>, bool)> {
        let ran = non_blank_command(ran);
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.entries.get(&key).and_then(|existing| {
            (self.continuation_proof_allows(
                existing,
                provider,
                runtime,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
            ) && existing.command_matches_record(ran))
            .then(|| {
                (
                    existing.execution_id.clone(),
                    existing.worktree_ownership == WorktreeOwnership::WorktreeEvicted,
                )
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn has_open_acp_progress_continuation_start(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: Option<&str>,
    ) -> bool {
        self.open_acp_progress_continuation_identity(
            provider,
            runtime,
            explicit_id,
            turn_generation,
            completion_turn_generation,
            still_live_in_worktrees,
            ran,
        )
        .is_some()
    }

    #[allow(clippy::too_many_arguments)]
    fn note_description(
        &mut self,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: &str,
    ) {
        let Some(ran) = non_blank_command(Some(ran)) else {
            return;
        };
        let provider_name = provider_key(provider);
        let max_evicted = self.max_evicted_turn_generation_for(provider_name, runtime.as_ref());
        let key = ReportedCommandStartKey {
            provider: provider_name,
            runtime,
            explicit_id: explicit_id.to_owned(),
        };
        let Some(existing) = self.entries.get_mut(&key) else {
            return;
        };
        if !existing.allows_same_turn_continuation(turn_generation, still_live_in_worktrees)
            || (!still_live_in_worktrees
                && !existing.execution_proof_allows(max_evicted, completion_turn_generation))
        {
            return;
        }
        // Statusless descriptions never restore `LiveOwner`: a worktree-evicted
        // entry stays `WorktreeEvicted` on match/fill and becomes `Ambiguous` +
        // `Inactive` on contradiction.
        match existing.command.as_deref() {
            None if !existing.require_explicit_command_match => {
                existing.command = Some(ran.to_owned());
            }
            Some(current) if current == ran => {}
            _ => {
                existing.mark_ambiguous();
            }
        }
    }

    fn note_worktree_reinstated(
        &mut self,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
    ) {
        let provider_name = provider_key(provider);
        let max_evicted = self.max_evicted_turn_generation_for(provider_name, runtime.as_ref());
        let key = ReportedCommandStartKey {
            provider: provider_name,
            runtime,
            explicit_id: explicit_id.to_owned(),
        };
        let allowed = self.entries.get(&key).is_some_and(|existing| {
            existing.phase == ReportedCommandStartPhase::Open
                && existing.turn_generation == turn_generation
                && existing.worktree_ownership == WorktreeOwnership::WorktreeEvicted
                && existing.execution_proof_allows(max_evicted, completion_turn_generation)
        });
        if !allowed {
            return;
        }
        self.clear_other_worktree_owners(explicit_id, Some(&key));
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.worktree_ownership = WorktreeOwnership::LiveOwner;
        }
    }

    fn note_unexplicit_start(
        &mut self,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        raw_key: &str,
    ) {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime,
            explicit_id: raw_key.to_owned(),
        };
        if let Some(existing) = self.entries.get_mut(&key)
            && matches!(
                existing.worktree_ownership,
                WorktreeOwnership::LiveOwner | WorktreeOwnership::WorktreeEvicted
            )
        {
            // An ID-less command now occupies the live raw key in
            // `running_command_worktrees`, so the earlier explicit-ID start no
            // longer exclusively owns or cleanly continues that raw key.
            existing.mark_ambiguous();
        }
        self.clear_other_worktree_owners(raw_key, None);
    }

    fn note_worktree_evicted(&mut self, evicted_key: &str) {
        for (key, record) in &mut self.entries {
            if key.explicit_id == evicted_key
                && record.worktree_ownership == WorktreeOwnership::LiveOwner
            {
                record.worktree_ownership = if record.phase == ReportedCommandStartPhase::Open {
                    WorktreeOwnership::WorktreeEvicted
                } else {
                    WorktreeOwnership::Inactive
                };
            }
        }
    }

    fn note_worktree_finished(&mut self, raw_key: &str) {
        for (key, record) in &mut self.entries {
            if key.explicit_id == raw_key
                && record.worktree_ownership == WorktreeOwnership::LiveOwner
            {
                record.worktree_ownership = WorktreeOwnership::Inactive;
            }
        }
    }

    fn note_abandoned(
        &mut self,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: &str,
    ) {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime,
            explicit_id: explicit_id.to_owned(),
        };
        if let Some(record) = self.entries.get_mut(&key) {
            record.worktree_ownership = WorktreeOwnership::Inactive;
            if matches!(
                record.phase,
                ReportedCommandStartPhase::Open | ReportedCommandStartPhase::PriorTurn
            ) {
                record.phase = ReportedCommandStartPhase::Abandoned;
            }
        }
    }

    fn note_turn_started(&mut self, keep_live: impl Fn(&str) -> bool) {
        for (key, record) in &mut self.entries {
            if !keep_live(&key.explicit_id) {
                record.worktree_ownership = WorktreeOwnership::Inactive;
            }
            if record.phase == ReportedCommandStartPhase::Open {
                record.phase = ReportedCommandStartPhase::PriorTurn;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn can_attribute_test_run_finish(
        &self,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        reported_command: Option<&str>,
        completion_turn_generation: Option<u64>,
        in_running_worktrees: bool,
    ) -> bool {
        let reported_command = non_blank_command(reported_command);
        let provider_name = provider_key(provider);
        let key = ReportedCommandStartKey {
            provider: provider_name,
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        if in_running_worktrees {
            let Some(record) = self.entries.get(&key) else {
                return true;
            };
            return record.is_unsettled() && record.command_matches_record(reported_command);
        }
        let max_evicted = self.max_evicted_turn_generation_for(provider_name, runtime);
        let Some(record) = self.entries.get(&key) else {
            return max_evicted.is_none();
        };
        record.is_unsettled()
            && record.command_matches_record(reported_command)
            && record.execution_proof_allows(max_evicted, completion_turn_generation)
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_finish(
        &mut self,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: Option<&str>,
        reported_command: Option<&str>,
        reported_command_conflicted: bool,
        completion_turn_generation: Option<u64>,
        in_running_worktrees: bool,
        is_terminal: bool,
    ) -> bool {
        let reported_command = non_blank_command(reported_command);
        let provider_name = provider_key(provider);
        let max_evicted = self.max_evicted_turn_generation_for(provider_name, runtime.as_ref());
        if in_running_worktrees {
            // Preserve base active-key behavior unconditionally. Only settle a
            // retained start entry when this completion unambiguously owns that
            // still-live entry; a later ID-less, conflicted, or
            // mismatched-command execution sharing the raw key never consumes
            // an earlier entry, and any conflicted or mismatched completion
            // requires an explicit matching command afterward so a later
            // sparse terminal cannot bypass the fence.
            if let Some(explicit_id) = explicit_id {
                let key = ReportedCommandStartKey {
                    provider: provider_name,
                    runtime,
                    explicit_id: explicit_id.to_owned(),
                };
                if let Some(record) = self.entries.get_mut(&key) {
                    let was_live_owner = record.worktree_ownership == WorktreeOwnership::LiveOwner;
                    if is_terminal && was_live_owner {
                        record.worktree_ownership = WorktreeOwnership::Inactive;
                    }
                    if record.is_unsettled() {
                        if reported_command_conflicted
                            || !record.command_matches_record(reported_command)
                        {
                            record.require_explicit_command_match = true;
                        } else if is_terminal
                            && was_live_owner
                            && record
                                .execution_proof_allows(max_evicted, completion_turn_generation)
                        {
                            record.mark_settled();
                        }
                    }
                }
            }
            return !reported_command_conflicted;
        }
        let Some(explicit_id) = explicit_id else {
            return false;
        };
        let key = ReportedCommandStartKey {
            provider: provider_name,
            runtime,
            explicit_id: explicit_id.to_owned(),
        };
        let Some(record) = self.entries.get_mut(&key) else {
            return false;
        };
        if !record.is_unsettled() {
            return false;
        }
        if reported_command_conflicted || !record.command_matches_record(reported_command) {
            record.require_explicit_command_match = true;
            return false;
        }
        if !record.execution_proof_allows(max_evicted, completion_turn_generation) {
            return false;
        }
        if is_terminal {
            record.mark_settled();
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn settle_carried_match(
        &mut self,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        raw_key: &str,
        explicit_id: Option<&str>,
        carried_execution_id: Option<&str>,
        exclude_turn_generation: Option<u64>,
        removed_live_worktree: bool,
    ) {
        if let Some(explicit_id) = explicit_id {
            let key = ReportedCommandStartKey {
                provider: provider_key(provider),
                runtime,
                explicit_id: explicit_id.to_owned(),
            };
            if let Some(record) = self.entries.get_mut(&key) {
                let is_excluded_successor = exclude_turn_generation
                    .is_some_and(|excluded| record.turn_generation == excluded);
                if !is_excluded_successor && record.is_unsettled() {
                    if carried_execution_id.is_some()
                        && record.execution_id.as_deref() == carried_execution_id
                    {
                        record.mark_settled();
                    } else {
                        // Carried match lacked or mismatched execution proof for
                        // this unsettled entry: do not treat as settled match and
                        // do not leave it reusable for a duplicate terminal.
                        record.mark_ambiguous();
                    }
                }
            }
        }
        if removed_live_worktree {
            self.note_worktree_finished(raw_key);
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EngramReportedCommandStarts {
    sessions: HashMap<String, SessionReportedStarts>,
}

impl EngramReportedCommandStarts {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_start(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        key: &str,
        explicit_id: Option<&str>,
        turn_generation: u64,
        ran: Option<&str>,
        still_live_in_worktrees: bool,
        is_acp_progress_update: bool,
        execution_id: Option<String>,
        protected_worktrees: Vec<Option<String>>,
        protected_unplaced: bool,
        reported_cwd: Option<&str>,
        start_workdir: Option<&str>,
        start_places: Option<EngramCommandPlaces>,
    ) {
        match explicit_id {
            Some(explicit_id) => {
                self.sessions
                    .entry(session_id.to_owned())
                    .or_default()
                    .note_start(
                        provider,
                        runtime,
                        explicit_id,
                        turn_generation,
                        ran,
                        still_live_in_worktrees,
                        is_acp_progress_update,
                        execution_id,
                        protected_worktrees,
                        protected_unplaced,
                        reported_cwd,
                        start_workdir,
                        start_places,
                    );
            }
            None => {
                if let Some(starts) = self.sessions.get_mut(session_id) {
                    starts.note_unexplicit_start(provider, runtime, key);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unsettled_entry_matches_command(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        command: Option<&str>,
        completion_turn_generation: Option<u64>,
    ) -> Option<bool> {
        self.sessions.get(session_id).and_then(|starts| {
            starts.unsettled_entry_matches_command(
                provider,
                runtime,
                explicit_id,
                command,
                completion_turn_generation,
            )
        })
    }

    pub(crate) fn has_entry(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> bool {
        self.sessions
            .get(session_id)
            .is_some_and(|starts| starts.has_entry(provider, runtime, explicit_id))
    }

    pub(crate) fn has_entry_or_evicted_history(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> bool {
        self.sessions.get(session_id).is_some_and(|starts| {
            starts.has_entry_or_evicted_history(provider, runtime, explicit_id)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mark_evicted_or_reused_unsettled_ambiguous_if_proved(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        is_acp_progress_update: bool,
    ) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.mark_evicted_or_reused_unsettled_ambiguous_if_proved(
                provider,
                runtime,
                explicit_id,
                turn_generation,
                completion_turn_generation,
                is_acp_progress_update,
            );
        }
    }

    pub(crate) fn has_unsettled_entry(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> bool {
        self.sessions
            .get(session_id)
            .is_some_and(|starts| starts.has_unsettled_entry(provider, runtime, explicit_id))
    }

    pub(crate) fn unsettled_late_placement_context(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> Option<RetainedLatePlacementContext> {
        self.sessions.get(session_id).and_then(|starts| {
            starts.unsettled_late_placement_context(provider, runtime, explicit_id)
        })
    }

    pub(crate) fn uncovered_write_worktrees(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        worktrees: &[Option<String>],
        unplaced: bool,
    ) -> Option<(Vec<Option<String>>, bool)> {
        self.sessions.get(session_id).and_then(|starts| {
            starts.uncovered_write_worktrees(provider, runtime, explicit_id, worktrees, unplaced)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_protected_write_worktrees(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        worktrees: &[Option<String>],
        unplaced: bool,
        cwd: Option<&str>,
    ) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.record_protected_write_worktrees(
                provider,
                runtime,
                explicit_id,
                worktrees,
                unplaced,
                cwd,
            );
        }
    }

    pub(crate) fn record_late_placement_evidence(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        command: Option<&str>,
        cwd: Option<&str>,
    ) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.record_late_placement_evidence(provider, runtime, explicit_id, command, cwd);
        }
    }

    pub(crate) fn note_unattributed_worktree_start(&mut self, session_id: &str, raw_key: &str) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.clear_other_worktree_owners(raw_key, None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_worktree_reinstated(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
    ) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.note_worktree_reinstated(
                provider,
                runtime,
                explicit_id,
                turn_generation,
                completion_turn_generation,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn has_open_continuation_start(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
    ) -> bool {
        self.sessions.get(session_id).is_some_and(|starts| {
            starts.has_open_continuation_start(
                provider,
                runtime,
                explicit_id,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn live_entry_allows_placement_update(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: Option<&str>,
    ) -> bool {
        self.sessions.get(session_id).is_some_and(|starts| {
            starts.live_entry_allows_placement_update(
                provider,
                runtime,
                explicit_id,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
                ran,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_acp_progress_continuation_identity(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: Option<&str>,
    ) -> Option<(Option<String>, bool)> {
        self.sessions.get(session_id).and_then(|starts| {
            starts.open_acp_progress_continuation_identity(
                provider,
                runtime,
                explicit_id,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
                ran,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn has_open_acp_progress_continuation_start(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: Option<&str>,
    ) -> bool {
        self.sessions.get(session_id).is_some_and(|starts| {
            starts.has_open_acp_progress_continuation_start(
                provider,
                runtime,
                explicit_id,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
                ran,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_description(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: &str,
        turn_generation: u64,
        completion_turn_generation: Option<u64>,
        still_live_in_worktrees: bool,
        ran: &str,
    ) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.note_description(
                provider,
                runtime,
                explicit_id,
                turn_generation,
                completion_turn_generation,
                still_live_in_worktrees,
                ran,
            );
        }
    }

    pub(crate) fn note_worktree_evicted(&mut self, session_id: &str, evicted_key: &str) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.note_worktree_evicted(evicted_key);
        }
    }

    pub(crate) fn note_worktree_finished(&mut self, session_id: &str, raw_key: &str) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.note_worktree_finished(raw_key);
        }
    }

    pub(crate) fn note_abandoned(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: Option<&str>,
    ) {
        let Some(explicit_id) = explicit_id else {
            return;
        };
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.note_abandoned(provider, runtime, explicit_id);
        }
    }

    pub(crate) fn note_turn_started(&mut self, session_id: &str, keep_live: impl Fn(&str) -> bool) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.note_turn_started(keep_live);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn can_attribute_test_run_finish(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        reported_command: Option<&str>,
        completion_turn_generation: Option<u64>,
        in_running_worktrees: bool,
    ) -> bool {
        match self.sessions.get(session_id) {
            Some(starts) => starts.can_attribute_test_run_finish(
                provider,
                runtime,
                explicit_id,
                reported_command,
                completion_turn_generation,
                in_running_worktrees,
            ),
            None => true,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observe_finish(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        explicit_id: Option<&str>,
        reported_command: Option<&str>,
        reported_command_conflicted: bool,
        completion_turn_generation: Option<u64>,
        in_running_worktrees: bool,
        is_terminal: bool,
    ) -> bool {
        match self.sessions.get_mut(session_id) {
            Some(starts) => starts.observe_finish(
                provider,
                runtime,
                explicit_id,
                reported_command,
                reported_command_conflicted,
                completion_turn_generation,
                in_running_worktrees,
                is_terminal,
            ),
            None => in_running_worktrees && !reported_command_conflicted,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settle_carried_match(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<RuntimeToken>,
        raw_key: &str,
        explicit_id: Option<&str>,
        carried_execution_id: Option<&str>,
        exclude_turn_generation: Option<u64>,
        removed_live_worktree: bool,
    ) {
        if let Some(starts) = self.sessions.get_mut(session_id) {
            starts.settle_carried_match(
                provider,
                runtime,
                raw_key,
                explicit_id,
                carried_execution_id,
                exclude_turn_generation,
                removed_live_worktree,
            );
        }
    }

    pub(crate) fn remove_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
    }

    #[cfg(test)]
    pub(crate) fn session_entry_count(&self, session_id: &str) -> usize {
        self.sessions
            .get(session_id)
            .map_or(0, |starts| starts.entries.len())
    }

    #[cfg(test)]
    pub(crate) fn entry_protected_worktree_count(
        &self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
    ) -> Option<usize> {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        self.sessions
            .get(session_id)
            .and_then(|starts| starts.entries.get(&key))
            .and_then(|record| record.placement.as_ref())
            .map(|placement| placement.protected_worktrees.len())
    }

    #[cfg(test)]
    pub(crate) fn seed_protected_worktrees_to_cap(
        &mut self,
        session_id: &str,
        provider: Agent,
        runtime: Option<&RuntimeToken>,
        explicit_id: &str,
        prefix: &str,
    ) {
        let key = ReportedCommandStartKey {
            provider: provider_key(provider),
            runtime: runtime.cloned(),
            explicit_id: explicit_id.to_owned(),
        };
        let placement = self
            .sessions
            .get_mut(session_id)
            .and_then(|starts| starts.entries.get_mut(&key))
            .and_then(|record| record.placement.as_mut())
            .expect("entry should hold retained placement state before cap seeding");
        assert!(
            !placement.protected_worktrees_overflowed,
            "entry must not already be overflowed before cap seeding"
        );
        let mut index = 0usize;
        while placement.protected_worktrees.len() < ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT {
            let synthetic = Some(format!("/synthetic/{prefix}-{index}"));
            if !placement.protected_worktrees.contains(&synthetic) {
                placement.protected_worktrees.push(synthetic);
            }
            index += 1;
        }
    }
}
