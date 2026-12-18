// Host-observed test executions beside index.rs. New file.
// Owns durable provider execution identity and visibility; command recognition,
// artifact validation, verification credit and tracker lifecycle stay with
// their existing adapters. A native exit never constitutes verification.

use crate::claude::{
    ClaudeObservationDisposition, ClaudeWorkOrigin, EngramObservationProvenance,
    claude_observation_disposition,
};
#[cfg(test)]
use crate::codex::record_codex_terminal_observation_visit;
use crate::declared_run::DeclaredRunReservation;
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_is_launch_only_focused_command,
    engram_launcher_observation_worktree, engram_local_project_root, engram_observed_check_root,
    engram_observed_focused_launch, engram_project_launcher_worktree,
};
use crate::engram::declared_tests::{EngramDeclaredBinding, engram_declared_start};
use crate::engram::host_adapter::{
    EngramControlWorkBinding, engram_project_for_session_locked, sha256_hex,
};
use crate::engram::source::EngramWorkSourceRoot;
use crate::engram::turn_checks::EngramHost;
use crate::engram::turn_checks::{
    EngramVerificationKind, collect_unassociated_launch_notices_locked,
};
use crate::persist::{PersistFence, PersistFenceTarget, PersistFenceWaiter, PersistTracked};
use crate::project_environment::AppliedProjectEnvironment;
use crate::state::sse_broadcast::PersistDispatch;
use crate::state::{AppState, PersistRequest, SessionRecord, StateInner};
use crate::test_run::InterruptTestRunMonitoringRequest;
#[cfg(test)]
use crate::test_run::TEST_RUN_PROJECTION_STARTED;
use crate::test_run::artifacts::test_run_observation_launch_unconfirmed;
use crate::test_run::compaction::{
    TestRunCompacted, test_run_compact_is_installed, test_run_compact_is_installed_with,
    test_run_compacted_summary, test_run_indexed_ids, test_run_unavailable_artifact,
};
use crate::test_run::evidence::{
    TestRunEvidenceAssociation, test_run_evidence_impact, test_run_source_summary,
};
use crate::test_run::native_completion::TestRunNativeCompletionRefusal;
use crate::test_run::registration::{
    TestRunRegistrationView, test_run_registered_fallback_from_observations,
    test_run_registration_view_from_observations, test_run_terminal_digest_matches,
    test_run_timestamp,
};
use crate::test_run::selected_launch::is_selected_check_command;
use crate::test_run::{TestRunDisk, test_run_display_path, test_run_path_key};
use crate::test_run::{
    TestRunEntry, TestRunPreset, TestRunState, TestRunSummary, test_run_effective_project_id,
};
use crate::wire::{ApiError, DeltaEvent};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path as FsPath;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod launcher_admission;
use launcher_admission::{LauncherPlan, LauncherRoots, possible_launcher_roots};
mod projection;
pub(crate) use projection::*;
mod declared_settlement;

mod untraced_declared;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_BEFORE_LATE_COMMAND_TARGET: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    pub(crate) static TEST_TEST_RUN_ASSOCIATION_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Full-history summary projections built on this thread.
    pub(crate) static TEST_TEST_RUN_FULL_PROJECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Lock-held full summary rebuilds (`test_run_full_summaries_locked`) on this thread.
    pub(crate) static TEST_RUN_LOCKED_FULL_SUMMARIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Rows, entries and retained records a single-identity lookup examines,
    // counted before any predicate filters them.
    pub(crate) static TEST_TEST_RUN_IDENTITY_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Candidate rows the lifecycle, receipt and check-association scans take
    // from the maintained history indexes, before their predicates filter.
    pub(crate) static TEST_TEST_RUN_INDEXED_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Fresh projection builds, entry rows, observation rows.
    pub(crate) static TEST_TEST_RUN_PROJECTION_WORK: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) };
    // Linear `TestRunIndex::find` lookups made on this thread.
    pub(crate) static TEST_TEST_RUN_INDEX_FINDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Run wait records read by compaction eligibility on this thread.
    pub(crate) static TEST_TEST_RUN_WAIT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Candidate observations visited by `test_run_artifact_fallback`.
    pub(crate) static TEST_RUN_FALLBACK_OBSERVATION_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LauncherOutputOwner {
    Recorder,
    CodexItem,
}

/// Keep a collision with the original, still-open launcher output. This
/// survives worker settlement, but ends with the provider invocation. Never
/// persist the invocation's arguments or attach them to the public summary.
#[derive(Clone)]
pub(crate) struct PendingLauncherOutput {
    pub(crate) owner: LauncherOutputOwner,
    // A shell may keep a previous cd or reset to its workdir. A POST names
    // one of these roots. Interference at the other must not affect it.
    roots: LauncherRoots,
    plain_overlaps: HashSet<String>,
    // The provider capture owns this proof until it is cut or dropped.
    // It never attaches an artifact or supplies verification evidence.
    pub(super) provisional_run: std::sync::Weak<TestRunObservedArtifact>,
    plan: LauncherPlan,
}

impl PendingLauncherOutput {
    pub(crate) fn plain_overlap(&self, root: &str) -> Option<bool> {
        self.roots
            .includes(root)
            .then(|| self.plain_overlaps.contains(root))
    }

    pub(crate) fn note_plain_worker(&mut self, root: &str) {
        if self.plain_overlap(root) == Some(false) {
            self.plain_overlaps.insert(root.to_owned());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchCompactionMode {
    Inline,
    DeferUnscoped,
    ScopedToCaller,
}

/// Drops `unclassified_commands` placeholders belonging to finished turns of
/// `session_id` (including `turn_generation` itself when `include_turn` is true
/// at turn close). Commands whose output can outlive a turn (such as Claude
/// background Bash tasks or Codex launcher items) supply their command at start
/// and live in `test_run_observations` / `pending_launcher_outputs`, never here.
pub(crate) fn clear_finished_unclassified_test_commands_locked(
    inner: &mut StateInner,
    session_id: &str,
    turn_generation: u64,
    include_turn: bool,
) {
    inner.test_runs.unclassified_commands.retain(|_, pending| {
        if pending.origin.session_id != session_id {
            return true;
        }
        if include_turn {
            pending.origin.turn_generation > turn_generation
        } else {
            pending.origin.turn_generation >= turn_generation
        }
    });
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunCommandObservation {
    pub(crate) execution_id: String,
    pub(crate) runtime_identity: Option<String>,
    pub(crate) tool_identity: String,
    pub(crate) grant_identity: Option<String>,
    pub(crate) command_fingerprint: String,
    pub(crate) turn_generation: u64,
    pub(crate) observed_at: String,
    pub(crate) summary: TestRunSummary,
    pub(crate) work_binding: Option<EngramControlWorkBinding>,
    pub(crate) source_root: Option<EngramWorkSourceRoot>,
    pub(crate) validated_unbound: bool,
    #[serde(default)]
    pub(crate) monitoring_interrupted_at: Option<String>,
    #[serde(default)]
    pub(crate) evidence: Vec<TestRunEvidenceAssociation>,
    #[serde(default)]
    pub(crate) artifact: Option<TestRunObservedArtifact>,
    // Kept separately from start-placement diagnostics. Only the original
    // provider event's later artifact correlation may update this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_completion_refusal: Option<TestRunNativeCompletionRefusal>,
    #[serde(default)]
    pub(crate) declared_artifact: Option<String>,
    // Original declaration and artifact start image, retained for the task's
    // ordinary END even when no native verification reservation was admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) declared_binding: Option<EngramDeclaredBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) declared_native: Option<DeclaredRunReservation>,
    /// A successful command result acknowledged only a detached/background launch.
    #[serde(default)]
    pub(crate) launch_only: bool,
    /// The observed command used a recognized selected-request launcher form.
    #[serde(default)]
    pub(crate) selected_launch: bool,
    // Minted only at the original execution's terminal provider boundary,
    // after positive host checks of both binding and reporting absence.
    #[serde(default)]
    pub(crate) final_unbound_proof: Option<TestRunFinalUnboundProof>,
    // The provider ended, but its declared artifact verdict is still being
    // applied by the producer. This is a settlement phase, not credit.
    #[serde(default)]
    pub(crate) declared_verdict_pending: bool,
}

impl TestRunCommandObservation {
    pub(crate) fn awaiting_runtime_report(&self) -> bool {
        !self.summary.interrupted
            && (self.declared_verdict_pending
                || (self.summary.ended_at.is_none()
                    && (self.summary.state == TestRunState::Running
                        || (self.launch_only && self.summary.state == TestRunState::Unknown))))
    }

    pub(crate) fn has_unconfirmed_launch(&self) -> bool {
        self.launch_only
            && self.summary.ended_at.is_none()
            && self.summary.state == TestRunState::Running
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunFinalUnboundProof {
    pub(crate) version: u8,
    pub(crate) terminal_identity: String,
}

pub(crate) fn test_run_final_unbound_identity(row: &TestRunCommandObservation) -> Option<String> {
    if !row.validated_unbound
        || row.work_binding.is_some()
        || row.source_root.is_some()
        || row.grant_identity.is_some()
        || !row.evidence.is_empty()
        || row.launch_only
        || row.runtime_identity.is_none()
        || row.summary.ended_at.is_none()
        || !matches!(
            row.summary.state,
            TestRunState::Passed | TestRunState::Failed
        )
    {
        return None;
    }
    // These are exact original execution and terminal facts, not mutable
    // runtime handles, current project configuration or artifact discovery.
    serde_json::to_vec(&(
        &row.execution_id,
        &row.runtime_identity,
        &row.tool_identity,
        &row.command_fingerprint,
        row.turn_generation,
        &row.summary.owner_session_id,
        &row.summary.project_id,
        &row.summary.worktree,
        &row.summary.started_at,
        &row.summary.ended_at,
        row.summary.state,
        row.summary.exit_code,
    ))
    .ok()
    .map(|bytes| sha256_hex(&bytes))
}

pub(crate) fn test_run_final_unbound_valid(row: &TestRunCommandObservation) -> bool {
    row.final_unbound_proof.as_ref().is_some_and(|proof| {
        proof.version == 1
            && test_run_final_unbound_identity(row).as_ref() == Some(&proof.terminal_identity)
    })
}

fn test_run_can_finalize_unbound(
    inner: &StateInner,
    index: usize,
    row: &TestRunCommandObservation,
) -> bool {
    let record = &inner.sessions[index];
    let engram = &record.engram;
    row.validated_unbound
        && row.summary.owner_session_id.as_deref() == Some(&record.session.id)
        && row.summary.project_id == record.session.project_id
        && row.runtime_identity.is_some()
        && row.runtime_identity
            == test_run_runtime_identity(record, &EngramObservationProvenance::Ambient)
        && row.turn_generation == record.active_turn_generation
        && engram_project_for_session_locked(inner, &record.session.id)
            .is_some_and(|project| project.engram.is_none())
        && engram.work_binding.is_none()
        && engram.unadmitted_active_turn.is_none()
        && engram.active_turn_checks.is_empty()
        && engram.carried_checks.is_empty()
        && engram.running_codex_tests.is_empty()
        && engram.carried_unmatched_launches.is_empty()
}

pub(crate) fn test_run_observation_boot(row: &mut TestRunCommandObservation) {
    // A known terminal execution is a durable fact. An ended provider row
    // whose declared verdict was not yet applied is still outstanding.
    if row.summary.ended_at.is_none() || row.declared_verdict_pending {
        row.monitoring_interrupted_at
            .get_or_insert_with(test_run_timestamp);
        row.summary.state = TestRunState::Unknown;
        row.summary.interrupted = true;
    } else if row
        .evidence
        .iter()
        .any(|association| association.verification_record_id.is_none())
    {
        row.monitoring_interrupted_at
            .get_or_insert_with(test_run_timestamp);
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestRunObservedArtifact {
    pub(crate) run_id: String,
    pub(crate) run_directory: String,
    pub(crate) request_identity: Option<String>,
    pub(crate) terminal_digest: Option<String>,
}

// Borrowed candidate selection over a live model or owned cut, never cached proof.
// Every selected row still passes the exact owner/path/request-or-digest and
// current durability/lifecycle predicates. Rebuilding at each cut also sees
// unstamped in-memory changes; run-id equality alone never grants authority.
pub(crate) struct TestRunProjection<'a> {
    pub(crate) entries: HashMap<&'a str, &'a TestRunEntry>,
    pub(crate) observations: HashMap<&'a str, Vec<&'a TestRunCommandObservation>>,
}

impl<'a> TestRunProjection<'a> {
    pub(crate) fn new(inner: &'a impl TestRunProjectionSource) -> Self {
        #[cfg(test)]
        if let Some(started) = TEST_RUN_PROJECTION_STARTED.with(|slot| slot.borrow_mut().take()) {
            started();
        }
        #[cfg(test)]
        TEST_TEST_RUN_PROJECTION_WORK.with(|count| {
            let (builds, entries, observations) = count.get();
            count.set((builds + 1, entries, observations));
        });
        let mut entries = HashMap::new();
        for entry in &inner.projection_index().entries {
            #[cfg(test)]
            TEST_TEST_RUN_PROJECTION_WORK.with(|count| {
                let (builds, entries, observations) = count.get();
                count.set((builds, entries + 1, observations));
            });
            entries
                .entry(entry.summary.run_id.as_str())
                .or_insert(entry);
        }
        let mut observations: HashMap<&str, Vec<_>> = HashMap::new();
        for row in inner.projection_observations().values() {
            #[cfg(test)]
            TEST_TEST_RUN_PROJECTION_WORK.with(|count| {
                let (builds, entries, observations) = count.get();
                count.set((builds, entries, observations + 1));
            });
            if let Some(artifact) = &row.artifact {
                observations
                    .entry(artifact.run_id.as_str())
                    .or_default()
                    .push(row);
            }
        }
        Self {
            entries,
            observations,
        }
    }

    pub(crate) fn observations(&self, run_id: &str) -> &[&'a TestRunCommandObservation] {
        self.observations
            .get(run_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

// Waiters are process-local and never part of the persisted authority image.
#[derive(Clone, Default)]
pub(crate) struct TestRunObservationPersistence(
    pub(crate)  Arc<
        Mutex<PersistTracked<BTreeMap<String, (TestRunCommandObservation, PersistFenceWaiter)>>>,
    >,
);

const TEST_RUN_OBSERVATION_PAGE_SIZE: usize = 32;

#[derive(Clone, Debug, Default)]
pub(crate) struct TestRunObservationCursors {
    pub(crate) unclassified: Option<String>,
    pub(crate) native: Option<String>,
    pub(crate) monitored: Option<String>,
    pub(crate) fences: Option<String>,
}

fn test_run_observation_page_end(keys: &[String]) -> Option<String> {
    if keys.len() == TEST_RUN_OBSERVATION_PAGE_SIZE {
        keys.last().cloned()
    } else {
        None
    }
}

fn test_run_observation_map_page<V>(
    rows: &BTreeMap<String, V>,
    cursor: &mut Option<String>,
) -> Vec<String> {
    use std::ops::Bound::{Excluded, Unbounded};

    let after = cursor.as_deref().map_or(Unbounded, Excluded);
    let keys: Vec<_> = rows
        .range::<str, _>((after, Unbounded))
        .take(TEST_RUN_OBSERVATION_PAGE_SIZE)
        .map(|(key, _)| key.clone())
        .collect();
    *cursor = test_run_observation_page_end(&keys);
    keys
}

fn test_run_observation_runtime_matches(
    inner: &StateInner,
    runtimes: &mut HashMap<String, Option<String>>,
    session_id: &str,
    expected: Option<&str>,
) -> bool {
    runtimes
        .entry(session_id.to_owned())
        .or_insert_with(|| {
            inner.find_session_index(session_id).and_then(|index| {
                test_run_runtime_identity(
                    &inner.sessions[index],
                    &EngramObservationProvenance::Ambient,
                )
            })
        })
        .as_deref()
        == expected
}

static NEXT_PROVISIONAL_LAUNCHER_ATTEMPT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
struct ProvisionalLauncherPlan {
    attempt_id: u64,
    turn_generation: u64,
    plan: LauncherPlan,
}

/// RAII handle for a pre-flush provisional launcher interference guard on an
/// existing unclassified `DeferredStart`. Dropping without `commit` clears
/// only this attempt's entry without locking `StateInner`.
pub(crate) struct DeferredLauncherProvisionalGuard {
    start: std::sync::Weak<DeferredStart>,
    attempt_id: u64,
    committed: bool,
}

impl Drop for DeferredLauncherProvisionalGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(start) = self.start.upgrade() {
            let mut provisional = start
                .provisional_plans
                .lock()
                .expect("deferred start provisional plans mutex poisoned");
            provisional.retain(|entry| entry.attempt_id != self.attempt_id);
        }
    }
}

// An original item can be held for provider proof or a late description.
// While the target is unknown, remember only roots whose writers settled
// during this start. Live writers are checked when the output is installed.
// A discarded frame drops the token without ever publishing an observation.
#[derive(Debug)]
struct DeferredStart {
    // A commandless ACP start gains a stable committed plan only after final
    // lock admission.
    plan: std::sync::OnceLock<LauncherPlan>,
    // Pre-flush provisional interference guards keyed per attempt and turn
    // generation. Never treated as a committed candidate identity.
    provisional_plans: Mutex<Vec<ProvisionalLauncherPlan>>,
    roots: std::sync::OnceLock<LauncherRoots>,
    runtime_identity: Option<String>,
}

impl DeferredStart {
    fn provisional_plan_matches(
        &self,
        current_turn_generation: u64,
        predicate: impl Fn(&LauncherPlan) -> bool,
    ) -> bool {
        let provisional = self
            .provisional_plans
            .lock()
            .expect("deferred start provisional plans mutex poisoned");
        provisional
            .iter()
            .any(|entry| entry.turn_generation == current_turn_generation && predicate(&entry.plan))
    }
}

#[derive(Debug)]
pub(crate) struct DeferredExposure {
    token: std::sync::Weak<DeferredStart>,
    session: String,
    // A Claude assistant frame can admit several Bash calls before the
    // recorder reaches the first one. Each call consumes its own token.
    awaiting_recorder: Option<String>,
    roots: HashSet<String>,
    // After the recorder installs its output only that output participates
    // in POST admission. The measured check may still be resolving.
    transferred: bool,
}

/// The exact frame, including checks without launcher output. Keep it live
/// until the check can sample current writers under the installation lock.
pub(crate) struct CheckStartExposure(Arc<DeferredStart>);

impl CheckStartExposure {
    pub(crate) fn overlapped(&self, inner: &StateInner, root: &str) -> bool {
        let token = Arc::downgrade(&self.0);
        inner
            .test_runs
            .deferred_exposures
            .iter()
            .any(|pending| pending.token.ptr_eq(&token) && pending.roots.contains(root))
    }
}

impl StateInner {
    fn unclassified_starts<'a>(
        &'a self,
        session_id: &'a str,
        runtime: Option<&'a str>,
        tool: &'a str,
        provenance: &'a EngramObservationProvenance,
    ) -> impl Iterator<Item = &'a TestRunUnclassifiedCommand> {
        self.test_runs
            .unclassified_commands
            .values()
            .filter(move |pending| {
                pending.origin.session_id == session_id
                    && pending.origin.runtime_identity.as_deref() == runtime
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
                            ClaudeWorkOrigin::Adopted { .. } | ClaudeWorkOrigin::Unattributed => {
                                false
                            }
                        },
                        EngramObservationProvenance::Ambient => true,
                    }
            })
    }

    pub(super) fn note_settling_plain_worker(&mut self, run: &str) {
        let Some(row) = self.test_run_registrations.get(run) else {
            return;
        };
        let Some(root) = row.pending_plain_writer.root() else {
            return;
        };
        self.test_runs.deferred_exposures.retain_mut(|pending| {
            if pending.token.strong_count() == 0 {
                return false;
            }
            if pending.session != row.initiating_session_id {
                pending.roots.insert(root.clone());
            }
            true
        });
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TestRunCommandOrigin {
    exposure: Option<Arc<DeferredStart>>,
    pub(crate) session_id: String,
    pub(crate) project_id: Option<String>,
    pub(crate) runtime_identity: Option<String>,
    pub(crate) tool_identity: String,
    pub(crate) turn_generation: u64,
    pub(crate) grant_identity: Option<String>,
    pub(crate) work_binding: Option<EngramControlWorkBinding>,
    pub(crate) source_root: Option<EngramWorkSourceRoot>,
    pub(crate) validated_unbound: bool,
}

// Only provider starts whose command text is not available yet. Process-local
// attribution, cleared at description/end/runtime loss; never credit authority.
#[derive(Clone, Debug)]
pub(crate) struct TestRunUnclassifiedCommand {
    pub(crate) origin: TestRunCommandOrigin,
    pub(crate) workdir: String,
    pub(crate) started_at: String,
    pub(crate) directories: Option<Vec<Option<String>>>,
    // Only used for admission when the original shell could not be placed
    // and a later description still supplies no working directory.
    fallback_directories: Option<Vec<Option<String>>>,
    pub(crate) project_environment_present: BTreeSet<String>,
}

/// What a command's start or description found of its invocation's original
/// start in the test-run registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestCommandOriginalStart {
    /// None: this frame may be the invocation's own start.
    None,
    /// An original start of the turn the frame names, or, for an Ambient
    /// frame, of the session's current turn. Also an original placeholder
    /// consumed now, or several that cannot be told apart.
    ThisTurn,
    /// Only a still-unended start an Ambient frame matched in an earlier turn
    /// of the session.
    EarlierTurn,
}

fn test_run_turn_generation(
    record: &SessionRecord,
    provenance: &EngramObservationProvenance,
) -> u64 {
    match provenance {
        EngramObservationProvenance::Runtime {
            turn_generation, ..
        } => *turn_generation,
        EngramObservationProvenance::Claude(origin) => match &origin.origin {
            ClaudeWorkOrigin::Attempt { turn_generation } => *turn_generation,
            ClaudeWorkOrigin::Adopted { turn_generation } => *turn_generation,
            ClaudeWorkOrigin::Unattributed => record.active_turn_generation,
        },
        EngramObservationProvenance::Ambient => record.active_turn_generation,
    }
}

fn format_test_run_execution_id(
    session_id: &str,
    runtime_identity: &Option<String>,
    turn_generation: u64,
    tool_identity: &str,
) -> String {
    format!(
        "observed-{}",
        sha256_hex(
            format!("{session_id}:{runtime_identity:?}:{turn_generation}:{tool_identity}")
                .as_bytes()
        )
    )
}

pub(crate) fn test_run_command_execution_id(
    record: &SessionRecord,
    provenance: &EngramObservationProvenance,
    key: &str,
) -> String {
    let runtime_identity = test_run_runtime_identity(record, provenance);
    let turn_generation = test_run_turn_generation(record, provenance);
    let tool_identity = sha256_hex(key.as_bytes());
    format_test_run_execution_id(
        &record.session.id,
        &runtime_identity,
        turn_generation,
        &tool_identity,
    )
}

impl TestRunCommandOrigin {
    // Called in the frame's first state read, before resolving directories or
    // flushing transcript output. Registers only a per-attempt provisional
    // interference guard without mutating the stable committed `OnceLock`.
    // Returns `(matched_existing_start, provisional_guard)`.
    pub(crate) fn describe_deferred_launcher_provisional(
        &self,
        inner: &StateInner,
        provenance: &EngramObservationProvenance,
        command: &EngramCheckCommand,
    ) -> (bool, Option<DeferredLauncherProvisionalGuard>) {
        let mut starts = inner.unclassified_starts(
            &self.session_id,
            self.runtime_identity.as_deref(),
            &self.tool_identity,
            provenance,
        );
        let Some(start) = starts
            .next()
            .and_then(|pending| pending.origin.exposure.as_ref())
        else {
            return (false, None);
        };
        if starts.next().is_some() {
            return (false, None);
        }
        // Never overwrite or shadow an already-committed stable plan.
        if start.plan.get().is_some() {
            return (true, None);
        }
        let attempt_id = NEXT_PROVISIONAL_LAUNCHER_ATTEMPT_ID.fetch_add(1, Ordering::Relaxed);
        start
            .provisional_plans
            .lock()
            .expect("deferred start provisional plans mutex poisoned")
            .push(ProvisionalLauncherPlan {
                attempt_id,
                turn_generation: self.turn_generation,
                plan: LauncherPlan::from_command(command),
            });
        (
            true,
            Some(DeferredLauncherProvisionalGuard {
                start: Arc::downgrade(start),
                attempt_id,
                committed: false,
            }),
        )
    }

    // Called only under Lock 2 after confirming final admission. Re-validates
    // live session, runtime identity, turn generation, unique tool start, and
    // exact guarded `DeferredStart`, then publishes the stable `OnceLock` plan
    // before removing this attempt's provisional entry (zero-gap handoff).
    pub(crate) fn commit_deferred_launcher_plan(
        &self,
        inner: &StateInner,
        provenance: &EngramObservationProvenance,
        command: &EngramCheckCommand,
        provisional_guard: &mut Option<DeferredLauncherProvisionalGuard>,
    ) -> bool {
        let Some(index) = inner.find_session_index(&self.session_id) else {
            return false;
        };
        let record = &inner.sessions[index];
        if record.active_turn_generation != self.turn_generation
            || test_run_runtime_identity(record, provenance) != self.runtime_identity
        {
            return false;
        }
        let mut starts = inner.unclassified_starts(
            &self.session_id,
            self.runtime_identity.as_deref(),
            &self.tool_identity,
            provenance,
        );
        let Some(start) = starts
            .next()
            .and_then(|pending| pending.origin.exposure.as_ref())
        else {
            return false;
        };
        if starts.next().is_some() {
            return false;
        }
        if let Some(guard) = provisional_guard.as_ref()
            && !guard
                .start
                .upgrade()
                .is_some_and(|guarded| Arc::ptr_eq(&guarded, start))
        {
            return false;
        }
        start
            .plan
            .get_or_init(|| LauncherPlan::from_command(command));
        if let Some(mut guard) = provisional_guard.take() {
            guard.committed = true;
            let mut provisional = start
                .provisional_plans
                .lock()
                .expect("deferred start provisional plans mutex poisoned");
            provisional.retain(|entry| entry.attempt_id != guard.attempt_id);
        }
        true
    }

    pub(crate) fn track_deferred_start(
        &mut self,
        inner: &mut StateInner,
        command: Option<&EngramCheckCommand>,
    ) {
        self.exposure = Some(self.track_start(inner, command, None));
    }

    pub(crate) fn track_frame_start(
        &self,
        inner: &mut StateInner,
        command: Option<&EngramCheckCommand>,
    ) -> CheckStartExposure {
        CheckStartExposure(self.track_start(inner, command, Some(self.execution_id())))
    }

    pub(crate) fn take_frame_start(&mut self, inner: &mut StateInner) -> bool {
        let execution = self.execution_id();
        for entry in &mut inner.test_runs.deferred_exposures {
            if entry.awaiting_recorder.as_ref() == Some(&execution)
                && let Some(token) = entry.token.upgrade()
            {
                entry.awaiting_recorder = None;
                self.exposure = Some(token);
                return true;
            }
        }
        false
    }

    fn track_start(
        &self,
        inner: &mut StateInner,
        command: Option<&EngramCheckCommand>,
        awaiting_recorder: Option<String>,
    ) -> Arc<DeferredStart> {
        let token = Arc::new(DeferredStart {
            plan: command
                .map(|command| LauncherPlan::from_command(command).into())
                .unwrap_or_default(),
            provisional_plans: Mutex::new(Vec::new()),
            roots: Default::default(),
            runtime_identity: self.runtime_identity.clone(),
        });
        let starts = &mut inner.test_runs.deferred_exposures;
        starts.retain(|pending| pending.token.strong_count() != 0);
        starts.push(DeferredExposure {
            session: self.session_id.clone(),
            awaiting_recorder,
            token: Arc::downgrade(&token),
            roots: HashSet::new(),
            transferred: false,
        });
        token
    }

    pub(crate) fn check_start_exposure(&self) -> Option<CheckStartExposure> {
        self.exposure.clone().map(CheckStartExposure)
    }

    pub(crate) fn resolve_deferred_worktree(&self, root: &FsPath) {
        if let Some(start) = &self.exposure {
            start.roots.get_or_init(|| LauncherRoots::at(root));
        }
    }

    /// Resolve admission independently of custody. Even a known shell
    /// directory can contain a launcher link to a different checkout.
    /// Return whether the original frame identified a matching launcher.
    pub(crate) fn resolve_possible_launcher_roots(
        &self,
        command: &EngramCheckCommand,
        workdir: &FsPath,
        directories: Option<&[Option<String>]>,
    ) -> bool {
        if let Some(start) = &self.exposure
            && start
                .plan
                .get()
                .is_some_and(|plan| !matches!(plan, LauncherPlan::Other))
        {
            start
                .roots
                .get_or_init(|| possible_launcher_roots(command, workdir, directories));
            return true;
        }
        false
    }

    pub(crate) fn execution_id(&self) -> String {
        format_test_run_execution_id(
            &self.session_id,
            &self.runtime_identity,
            self.turn_generation,
            &self.tool_identity,
        )
    }
    pub(crate) fn capture(
        inner: &StateInner,
        index: usize,
        provenance: &EngramObservationProvenance,
        key: &str,
    ) -> Self {
        let record = &inner.sessions[index];
        let project = engram_project_for_session_locked(inner, &record.session.id);
        let owns_current = claude_observation_disposition(record, provenance)
            == ClaudeObservationDisposition::Current;
        let work_binding = owns_current
            .then(|| record.engram.work_binding.clone())
            .flatten();
        Self {
            exposure: None,
            session_id: record.session.id.clone(),
            project_id: record.session.project_id.clone(),
            runtime_identity: test_run_runtime_identity(record, provenance),
            tool_identity: sha256_hex(key.as_bytes()),
            turn_generation: test_run_turn_generation(record, provenance),
            // The stored field is only a correlation bucket. It carries the
            // observed host-turn identity and grants no verification credit.
            grant_identity: owns_current
                .then(|| {
                    record
                        .engram
                        .observed_turn_ref()
                        .map(|owner| sha256_hex(owner.as_bytes()))
                })
                .flatten(),
            work_binding: work_binding.clone(),
            source_root: project
                .and_then(|project| project.engram.as_ref())
                .and_then(|settings| settings.authority_store_key.as_ref())
                .and_then(|store| {
                    work_binding.as_ref().and_then(|binding| {
                        inner
                            .engram_work_source_roots
                            .iter()
                            .find(|root| {
                                &root.store == store
                                    && root.work_id == binding.work_id
                                    && root.claim_id == binding.claim_id
                            })
                            .cloned()
                    })
                }),
            validated_unbound: owns_current
                && project.is_some_and(|project| project.engram.is_none())
                && record.engram.work_binding.is_none(),
        }
    }
}

impl std::fmt::Debug for TestRunObservationPersistence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestRunObservationPersistence")
            .finish_non_exhaustive()
    }
}

pub(crate) fn test_run_runtime_identity(
    record: &SessionRecord,
    provenance: &EngramObservationProvenance,
) -> Option<String> {
    let runtime = match provenance {
        EngramObservationProvenance::Ambient => record.runtime.runtime_token(),
        EngramObservationProvenance::Runtime { token, .. } => Some(token.clone()),
        EngramObservationProvenance::Claude(origin) => Some(origin.token.clone()),
    }?;
    // Runtime tokens and provider tool keys remain host-private. Only opaque
    // hashes participate in the durable identity and no token reaches the UI.
    Some(sha256_hex(format!("{runtime:?}").as_bytes()))
}

impl AppState {
    pub(crate) fn interrupt_test_run_monitoring(
        &self,
        run_id: &str,
        request: InterruptTestRunMonitoringRequest,
    ) -> Result<TestRunSummary, ApiError> {
        let reason = request.reason.trim();
        if reason.is_empty() || reason.len() > 1024 {
            return Err(ApiError::bad_request(
                "monitoring interruption requires a reason of 1–1024 bytes",
            ));
        }
        let detail = format!(
            "Operator stopped monitoring this execution: {reason}. This action establishes neither workload completion nor a test verdict."
        );
        let (expected, waiter) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let row = inner.test_run_observations.get(run_id).ok_or_else(|| {
                ApiError::not_found("no exact host-observed execution with this id")
            })?;
            if row.summary.owner_session_id.as_deref() != Some(request.owner_session_id.as_str())
                || row.summary.started_at.as_deref() != Some(request.started_at.as_str())
            {
                return Err(ApiError::conflict(
                    "observed execution owner or start no longer matches",
                ));
            }
            // A correlated launcher owns its own disposition. Never alter it
            // indirectly through an observed alias, even when it is still live.
            if row.artifact.is_some()
                || inner.test_runs.registered.contains(run_id)
                || inner.test_run_registrations.contains_key(run_id)
                || inner.test_runs.find(run_id).is_some()
            {
                return Err(ApiError::conflict(
                    "launcher runs cannot be interrupted through host monitoring",
                ));
            }
            let duplicate = row.summary.state == TestRunState::Unknown
                && row.summary.interrupted
                && row.monitoring_interrupted_at.is_some()
                && row.summary.error.as_deref() == Some(detail.as_str());
            if row.summary.ended_at.is_some()
                || (!duplicate
                    && (row.summary.interrupted
                        || !matches!(
                            row.summary.state,
                            TestRunState::Running | TestRunState::Unknown
                        )))
            {
                return Err(ApiError::conflict(
                    "execution already has a terminal or monitoring disposition",
                ));
            }
            let expected = if duplicate {
                row.clone()
            } else {
                let row = inner
                    .test_run_observations
                    .update(run_id, |row| {
                        row.summary.state = TestRunState::Unknown;
                        row.summary.interrupted = true;
                        row.monitoring_interrupted_at = Some(test_run_timestamp());
                        row.summary.error = Some(detail.clone());
                        // ended_at/exit_code/evidence and the runtime remain untouched.
                        row.clone()
                    })
                    .expect("observation checked under the same state lock");
                self.persist_test_command_observation_locked(&mut inner, row.clone());
                row
            };
            if inner.test_runs.observations_durable.contains(run_id) {
                return Ok(test_run_observation_summary(&inner, &expected));
            }
            if inner.test_runs.observations_failed.contains(run_id) {
                return Err(ApiError::internal(
                    "monitoring disposition changed in memory but persistence failed; inspect the row before retrying",
                ));
            }
            // Keep the observation owner's own persistence waiter intact. This
            // request waits off-lock on an exact durable read-back, not a scan.
            let (fence, waiter) = PersistFence::new(
                PersistFenceTarget::TestRunObservation(Box::new(expected.clone())),
                std::time::Instant::now() + Duration::from_secs(5),
            );
            self.persist_tx.send(PersistRequest::Fence(Box::new(fence)))
                .map_err(|_| ApiError::internal("monitoring disposition persistence unavailable; inspect the row before retrying"))?;
            (expected, waiter)
        };
        waiter.wait().map_err(|error| ApiError::internal(format!(
            "monitoring disposition not durably confirmed ({error:?}); inspect the row before retrying"
        )))?;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if inner.test_run_observations.get(run_id) != Some(&expected) {
            return Err(ApiError::conflict(
                "observed execution changed while confirming persistence; inspect its current disposition",
            ));
        }
        // Finish only this exact observation. An operator request must not
        // sweep unrelated executions whose provider runtime may have changed.
        let pending = inner.test_runs.observation_persistence.clone();
        let mut pending = pending.0.lock().expect("test observation mutex poisoned");
        if pending.get(run_id).is_some_and(|(row, _)| row == &expected) {
            pending.remove(run_id);
        }
        drop(pending);
        inner.test_runs.observations_failed.remove(run_id);
        // Neither a fence nor a failure holds the run back from compaction now.
        inner.test_runs.compaction_examined_revision = None;
        if inner
            .test_runs
            .observations_durable
            .insert(run_id.to_owned())
            && let Ok(revision) = self.commit_delta_locked(&mut inner)
        {
            let run = test_run_observation_summary(&inner, &expected);
            self.publish_delta_locked(&inner, DeltaEvent::TestRunChanged { revision, run });
        }
        Ok(test_run_observation_summary(&inner, &expected))
    }

    pub(crate) fn remember_unclassified_test_command(
        &self,
        origin: TestRunCommandOrigin,
        workdir: String,
        started_at: String,
        directories: Option<Vec<Option<String>>>,
        write_directories: Option<&[Option<String>]>,
    ) {
        if origin.runtime_identity.is_none() {
            return;
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let present = inner
            .find_session_index(&origin.session_id)
            .map(|index| {
                inner.sessions[index]
                    .project_environment
                    .values
                    .present_names()
            })
            .unwrap_or_default();
        inner
            .test_runs
            .unclassified_commands
            .entry(origin.execution_id())
            .or_insert(TestRunUnclassifiedCommand {
                origin,
                workdir,
                started_at,
                fallback_directories: write_directories
                    .filter(|_| directories.is_none())
                    .map(|dirs| dirs.to_vec()),
                directories,
                project_environment_present: present,
            });
    }

    pub(crate) fn observe_test_command_description(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        ran: Option<&str>,
        cwd: Option<&str>,
    ) -> TestCommandOriginalStart {
        let Some(ran) = ran else {
            return TestCommandOriginalStart::None;
        };
        let (pending, local_project_root) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return TestCommandOriginalStart::None;
            };
            let runtime = test_run_runtime_identity(&inner.sessions[index], provenance);
            let tool = sha256_hex(key.as_bytes());
            let mut candidates =
                inner.unclassified_starts(session_id, runtime.as_deref(), &tool, provenance);
            let Some(pending) = candidates.next().cloned() else {
                // Further ACP pending/in-progress frames may repeat a start
                // after its original placeholder has already been consumed.
                // An Ambient frame carries no turn, so it matches its
                // invocation's still-unended start in any turn; whether that
                // start is of the session's current turn is kept apart.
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
                                ClaudeWorkOrigin::Adopted { .. }
                                | ClaudeWorkOrigin::Unattributed => false,
                            },
                            EngramObservationProvenance::Ambient => true,
                        }
                }) {
                    // A frame that names its turn matched only that turn.
                    if !matches!(provenance, EngramObservationProvenance::Ambient)
                        || row.turn_generation == current_turn
                    {
                        return TestCommandOriginalStart::ThisTurn;
                    }
                    found = TestCommandOriginalStart::EarlierTurn;
                }
                return found;
            };
            if candidates.next().is_some() {
                // Ambiguous original starts cannot acquire the current owner.
                return TestCommandOriginalStart::ThisTurn;
            }
            let local_project_root =
                engram_local_project_root(&inner.projects, pending.origin.project_id.as_deref());
            (pending, local_project_root)
        };
        let places = cwd
            .map(|directory| vec![Some(directory.to_owned())])
            .or(pending.directories.clone());
        let recognised = EngramHost::recognized_check(ran);
        let focused_launch = recognised
            .is_none()
            .then(|| engram_observed_focused_launch(ran, provenance))
            .flatten();
        // Some providers first report command text at completion. Preserve
        // the same admission boundary before looking for declarations on disk.
        if let Some(start) = &pending.origin.exposure
            && let Some(command) = recognised
                .as_ref()
                .filter(|cmd| EngramHost::launcher_arguments(cmd).is_some())
                .or(focused_launch.as_ref())
        {
            start
                .plan
                .get_or_init(|| LauncherPlan::from_command(command));
        }
        let mut declared = recognised
            .is_none()
            .then(|| {
                engram_declared_start(
                    Some(ran),
                    FsPath::new(&pending.workdir),
                    places.as_deref(),
                    None,
                )
                .0
            })
            .flatten();
        if let Some((_, _, binding)) = &mut declared {
            AppliedProjectEnvironment::bind_present_names(
                &pending.project_environment_present,
                binding,
            );
        }
        let observation_command = recognised
            .as_ref()
            .or_else(|| declared.as_ref().map(|(command, _, _)| command));
        let launch_observation = focused_launch.filter(|_| observation_command.is_none());
        let Some(command) = observation_command.or(launch_observation.as_ref()) else {
            return TestCommandOriginalStart::ThisTurn;
        };
        if command.kind != EngramVerificationKind::Test {
            return TestCommandOriginalStart::ThisTurn;
        }
        let workdir = FsPath::new(&pending.workdir);
        let mut directories = places.as_deref();
        let target = if launch_observation.is_some() {
            // An explicit cwd at the start belongs to the original
            // invocation. A late frame can supply a previously missing cwd.
            directories = match pending.directories.as_deref() {
                Some(directories @ [Some(_)]) => Some(directories),
                _ => places.as_deref(),
            };
            engram_launcher_observation_worktree(
                command,
                workdir,
                directories,
                pending.origin.source_root.as_ref(),
            )
            .map(|target| target.root)
            .or_else(|| {
                engram_project_launcher_worktree(
                    command,
                    workdir,
                    local_project_root.as_deref().map(FsPath::new),
                    directories,
                )
            })
        } else {
            engram_observed_check_root(
                command,
                workdir,
                places.as_deref(),
                pending.origin.source_root.as_ref(),
            )
            .or_else(|| {
                engram_project_launcher_worktree(
                    command,
                    workdir,
                    local_project_root.as_deref().map(FsPath::new),
                    places.as_deref(),
                )
            })
        };
        pending.origin.resolve_possible_launcher_roots(
            command,
            workdir,
            directories.or(pending.fallback_directories.as_deref()),
        );
        let worktree = target.unwrap_or_default();
        let id = pending.origin.execution_id();
        self.observe_test_command_start(
            pending.origin,
            command,
            &worktree,
            &pending.started_at,
            declared.as_ref().map(|(_, _, binding)| binding),
        );
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .test_runs
            .unclassified_commands
            .remove(&id);
        TestCommandOriginalStart::ThisTurn
    }

    pub(crate) fn observe_test_command_start(
        &self,
        origin: TestRunCommandOrigin,
        command: &EngramCheckCommand,
        worktree: impl AsRef<FsPath>,
        started_at: &str,
        declared: Option<&EngramDeclaredBinding>,
    ) {
        self.observe_test_command_start_with_native(
            origin, command, worktree, started_at, declared, None,
        );
    }

    pub(crate) fn observe_test_command_start_with_native(
        &self,
        origin: TestRunCommandOrigin,
        command: &EngramCheckCommand,
        worktree: impl AsRef<FsPath>,
        started_at: &str,
        declared: Option<&EngramDeclaredBinding>,
        native: Option<DeclaredRunReservation>,
    ) {
        if command.kind != EngramVerificationKind::Test {
            return;
        }
        // Keep the resolved path for admission. A display alias such as
        // macOS /tmp loses the canonical /private prefix.
        let worktree = worktree.as_ref();
        origin.resolve_deferred_worktree(worktree);
        let display = if native.is_some() {
            worktree.to_string_lossy().into_owned()
        } else {
            test_run_display_path(worktree)
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let TestRunCommandOrigin {
            exposure,
            session_id,
            project_id,
            runtime_identity,
            tool_identity,
            turn_generation,
            grant_identity,
            work_binding,
            source_root,
            validated_unbound,
        } = origin;
        let execution_id = format!(
            "observed-{}",
            sha256_hex(
                format!("{session_id}:{runtime_identity:?}:{turn_generation}:{tool_identity}")
                    .as_bytes()
            )
        );
        if inner.test_run_observations.contains_key(&execution_id)
            || inner
                .test_run_compacted
                .index()
                .execution(&execution_id)
                .next()
                .is_some()
        {
            return;
        }
        let launch_only = native.is_none()
            && (EngramHost::is_launch_only(command, EngramCommandExit::Code(0))
                || command.argv.get(1..).is_some_and(|args| {
                    engram_is_launch_only_focused_command(&command.program, args)
                }));
        let selected_launch = is_selected_check_command(command);
        if native.is_none()
            && command.simple
            && EngramHost::launcher_arguments(command).is_some()
            && let Some(index) = inner.find_session_index(&session_id)
            && runtime_identity.is_some()
            && runtime_identity
                == test_run_runtime_identity(
                    &inner.sessions[index],
                    &EngramObservationProvenance::Ambient,
                )
        {
            let roots = exposure
                .as_ref()
                .and_then(|start| start.roots.get())
                .cloned()
                .unwrap_or_else(|| LauncherRoots::at(worktree));
            let mut plain_overlaps = roots.live_overlaps(&inner, &session_id);
            // Transfer under the admission lock so the invocation participates
            // exactly once on either side of provider confirmation.
            if let Some(token) = &exposure {
                let token = Arc::downgrade(token);
                let starts = &mut inner.test_runs.deferred_exposures;
                if let Some(start) = starts
                    .iter_mut()
                    .find(|pending| pending.token.ptr_eq(&token))
                {
                    plain_overlaps
                        .extend(start.roots.iter().filter(|r| roots.includes(r)).cloned());
                    start.transferred = true;
                }
            }
            let output = PendingLauncherOutput {
                owner: LauncherOutputOwner::Recorder,
                roots,
                plain_overlaps,
                provisional_run: Default::default(),
                plan: exposure
                    .and_then(|start| start.plan.get().cloned())
                    .unwrap_or_else(|| LauncherPlan::from_command(command)),
            };
            inner.sessions[index]
                .pending_launcher_outputs
                .entry(execution_id.clone())
                .or_insert(output);
        }
        let observation = TestRunCommandObservation {
            execution_id: execution_id.clone(),
            runtime_identity,
            tool_identity,
            grant_identity,
            command_fingerprint: EngramHost::check_fingerprint(command),
            turn_generation,
            observed_at: test_run_timestamp(),
            work_binding,
            source_root,
            validated_unbound,
            monitoring_interrupted_at: None,
            final_unbound_proof: None,
            declared_verdict_pending: false,
            evidence: Vec::new(),
            native_completion_refusal: None,
            artifact: native.as_ref().map(|start| TestRunObservedArtifact {
                run_id: start.run_id.clone(),
                run_directory: start.run_directory.clone(),
                request_identity: Some(start.request_identity.clone()),
                terminal_digest: None,
            }),
            declared_native: native,
            declared_binding: declared.cloned(),
            declared_artifact: declared
                .map(|binding| test_run_display_path(FsPath::new(&binding.artifact_canonical))),
            launch_only,
            selected_launch,
            summary: TestRunSummary {
                registration: TestRunRegistrationView::default(),
                run_id: execution_id.clone(),
                project_id,
                worktree: display,
                run_dir: String::new(),
                preset: if EngramHost::is_full_launcher(command) {
                    TestRunPreset::Full
                } else {
                    TestRunPreset::Focused
                },
                // Recognition supplies a bounded runner name; arbitrary
                // shell text or credentials are not copied into this row.
                command: Some(vec![command.program.clone()]),
                command_truncated: false,
                detached: None,
                state: TestRunState::Running,
                unknown_reason: None,
                interrupted: false,
                current_stage: None,
                stages: Vec::new(),
                owner_session_id: Some(session_id.to_owned()),
                notify_to: None,
                notify_session_id: None,
                started_at: Some(started_at.to_owned()),
                ended_at: None,
                exit_code: None,
                error: None,
                detail_version: None,
            },
        };
        inner
            .test_run_observations
            .insert(execution_id, observation.clone());
        self.persist_test_command_observation_locked(&mut inner, observation);
    }

    /// Capture original executions before END. Their locator may still be
    /// parsed off-lock after the provider row acquires a terminal status.
    pub(crate) fn pending_launcher_outputs_locked(
        inner: &StateInner,
        index: usize,
        provenance: &EngramObservationProvenance,
        key: &str,
    ) -> Vec<String> {
        Self::launcher_outputs_for_tool_locked(
            inner,
            index,
            provenance,
            key,
            Some(LauncherOutputOwner::Recorder),
        )
    }

    pub(crate) fn launcher_outputs_for_tool_locked(
        inner: &StateInner,
        index: usize,
        provenance: &EngramObservationProvenance,
        key: &str,
        owner: Option<LauncherOutputOwner>,
    ) -> Vec<String> {
        let record = &inner.sessions[index];
        if record.pending_launcher_outputs.is_empty() {
            return Vec::new();
        }
        let runtime = test_run_runtime_identity(record, provenance);
        let tool = sha256_hex(key.as_bytes());
        let turn = match provenance {
            EngramObservationProvenance::Runtime {
                turn_generation, ..
            } => Some(*turn_generation),
            EngramObservationProvenance::Claude(origin) => match &origin.origin {
                ClaudeWorkOrigin::Attempt { turn_generation }
                | ClaudeWorkOrigin::Adopted { turn_generation } => Some(*turn_generation),
                ClaudeWorkOrigin::Unattributed => None,
            },
            EngramObservationProvenance::Ambient => None,
        };
        record
            .pending_launcher_outputs
            .iter()
            .filter_map(|(id, actual)| owner.is_none_or(|o| o == actual.owner).then_some(id))
            .filter(|id| {
                inner.test_run_observations.get(*id).is_some_and(|row| {
                    row.runtime_identity == runtime
                        && row.tool_identity == tool
                        && turn.is_none_or(|t| row.turn_generation == t)
                })
            })
            .cloned()
            .collect()
    }

    /// A late provider end no longer has that turn's recorder. Close its exact
    /// launch obligation and project the same unknown outcome for a missing artifact.
    pub(crate) fn finish_late_launcher_output(&self, session_id: &str, execution: &str) {
        let notices = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let closed = inner.sessions[index]
                .pending_launcher_outputs
                .remove(execution)
                .is_some();
            if closed
                && let Some(Some(row)) = inner.test_run_observations.update(execution, |row| {
                    if row.launch_only
                        && row.artifact.is_none()
                        && row.summary.state == TestRunState::Running
                    {
                        test_run_observation_launch_unconfirmed(row);
                        Some(row.clone())
                    } else {
                        None
                    }
                })
            {
                self.persist_test_command_observation_locked(&mut inner, row);
            }
            if closed {
                collect_unassociated_launch_notices_locked(&mut inner, index, session_id)
            } else {
                Vec::new()
            }
        };
        self.publish_unassociated_launch_notices(session_id, notices);
    }

    pub(crate) fn finish_launcher_outputs(&self, session_id: &str, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if let Some(index) = inner.find_session_index(session_id) {
            for id in ids {
                inner.sessions[index].pending_launcher_outputs.remove(&id);
            }
        }
    }

    /// Ends the session's open rows for `key` with the runtime's exit and
    /// returns the execution ids this call actually ended: rows still open
    /// when selected that it marked ended, never a background launch or a
    /// launch-only row it only noted, nor a row an earlier end already closed.
    pub(crate) fn observe_test_command_end(
        &self,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        exit: Option<EngramCommandExit>,
    ) -> Vec<String> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        self.observe_test_command_end_locked(&mut inner, session_id, provenance, key, exit, None)
    }

    // Reused by terminal Claude task notifications while their current-runtime
    // fence and outstanding-work retirement still hold the same state lock.
    pub(crate) fn observe_test_command_end_locked(
        &self,
        inner: &mut StateInner,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        exit: Option<EngramCommandExit>,
        unknown_detail: Option<&str>,
    ) -> Vec<String> {
        self.observe_test_command_end_locked_with_declared_phase(
            inner,
            session_id,
            provenance,
            key,
            exit,
            unknown_detail,
            false,
        )
    }

    fn observe_test_command_end_locked_with_declared_phase(
        &self,
        inner: &mut StateInner,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        exit: Option<EngramCommandExit>,
        unknown_detail: Option<&str>,
        declared_verdict_pending: bool,
    ) -> Vec<String> {
        self.observe_test_command_end_locked_with_declared_phase_excluding(
            inner,
            session_id,
            provenance,
            key,
            exit,
            unknown_detail,
            declared_verdict_pending,
            None,
            None,
        )
    }

    fn observe_test_command_end_locked_with_declared_phase_excluding(
        &self,
        inner: &mut StateInner,
        session_id: &str,
        provenance: &EngramObservationProvenance,
        key: &str,
        exit: Option<EngramCommandExit>,
        unknown_detail: Option<&str>,
        declared_verdict_pending: bool,
        exclude_turn_generation: Option<u64>,
        only_execution_id: Option<&str>,
    ) -> Vec<String> {
        let Some(index) = inner.find_session_index(session_id) else {
            return Vec::new();
        };
        let runtime_identity = test_run_runtime_identity(&inner.sessions[index], provenance);
        let tool_identity = sha256_hex(key.as_bytes());
        if exit != Some(EngramCommandExit::NotFinished) {
            inner.test_runs.unclassified_commands.retain(|_, pending| {
                !(pending.origin.session_id == session_id
                    && pending.origin.runtime_identity == runtime_identity
                    && pending.origin.tool_identity == tool_identity
                    && exclude_turn_generation
                        .is_none_or(|excluded| pending.origin.turn_generation != excluded)
                    && only_execution_id.is_none_or(|only| pending.origin.execution_id() == only))
            });
        }
        let turn = match provenance {
            EngramObservationProvenance::Runtime {
                turn_generation, ..
            } => Some(*turn_generation),
            EngramObservationProvenance::Claude(origin) => match &origin.origin {
                ClaudeWorkOrigin::Attempt { turn_generation } => Some(*turn_generation),
                ClaudeWorkOrigin::Adopted { .. } | ClaudeWorkOrigin::Unattributed => None,
            },
            EngramObservationProvenance::Ambient => None,
        };
        let row_matches = |row: &&TestRunCommandObservation| {
            row.summary.owner_session_id.as_deref() == Some(session_id)
                && row.runtime_identity == runtime_identity
                && row.tool_identity == tool_identity
                && turn.is_none_or(|turn| row.turn_generation == turn)
                && exclude_turn_generation.is_none_or(|excluded| row.turn_generation != excluded)
                && only_execution_id.is_none_or(|only| row.execution_id == only)
                && row.summary.ended_at.is_none()
                && inner.sessions[index]
                    .pending_launcher_outputs
                    .get(&row.execution_id)
                    .map(|output| output.owner)
                    != Some(LauncherOutputOwner::CodexItem)
        };
        let matches: Vec<String> = if let Some(only) = only_execution_id {
            inner
                .test_run_observations
                .get(only)
                .into_iter()
                .inspect(|_| {
                    #[cfg(test)]
                    record_codex_terminal_observation_visit();
                })
                .filter(row_matches)
                .map(|row| row.execution_id.clone())
                .collect()
        } else {
            let bucket = (
                Some(session_id.to_owned()),
                runtime_identity.clone(),
                tool_identity.clone(),
            );
            inner
                .test_run_observations
                .index()
                .runtime_tool(&bucket)
                .filter_map(|id| inner.test_run_observations.get(id))
                .inspect(|_| {
                    #[cfg(test)]
                    record_codex_terminal_observation_visit();
                })
                .filter(row_matches)
                .map(|row| row.execution_id.clone())
                .collect()
        };
        let mut ended = Vec::new();
        for id in &matches {
            let mut transitioned = false;
            let can_finalize = inner
                .test_run_observations
                .get(id)
                .is_some_and(|row| test_run_can_finalize_unbound(inner, index, row));
            // The row to persist, if this exit changes it; the same branches
            // as before, applied through the indexed store's update.
            let persist = inner.test_run_observations.update(id, |row| {
                if exit == Some(EngramCommandExit::NotFinished) {
                    if row.summary.preset == TestRunPreset::Full {
                        row.launch_only = true;
                        test_run_observation_launch_unconfirmed(row);
                        return Some(row.clone());
                    }
                    return None;
                }
                if row.launch_only {
                    // The launcher returning (even with exit 0) is not the
                    // run's terminal outcome. Only its exact artifact may
                    // supply that.
                    test_run_observation_launch_unconfirmed(row);
                    return Some(row.clone());
                }
                row.summary.ended_at = Some(test_run_timestamp());
                row.declared_verdict_pending = declared_verdict_pending
                    && matches.len() == 1
                    && row.declared_artifact.is_some();
                transitioned = true;
                row.summary.state = if matches.len() != 1 {
                    TestRunState::Unknown
                } else {
                    match exit {
                        Some(EngramCommandExit::Code(0) | EngramCommandExit::ReportedSuccess) => {
                            TestRunState::Passed
                        }
                        Some(EngramCommandExit::Code(_)) => TestRunState::Failed,
                        _ => TestRunState::Unknown,
                    }
                };
                row.summary.exit_code = match exit {
                    Some(EngramCommandExit::Code(code)) => Some(code),
                    _ => None,
                };
                if row.summary.state == TestRunState::Unknown
                    && let Some(detail) = unknown_detail
                {
                    row.summary.error = Some(detail.to_owned());
                }
                if matches.len() == 1 && can_finalize {
                    row.final_unbound_proof =
                        test_run_final_unbound_identity(row).map(|terminal_identity| {
                            TestRunFinalUnboundProof {
                                version: 1,
                                terminal_identity,
                            }
                        });
                }
                Some(row.clone())
            });
            if let Some(Some(observation)) = persist {
                self.persist_test_command_observation_locked(inner, observation);
            }
            if transitioned {
                ended.push(id.clone());
            }
        }
        ended
    }

    pub(crate) fn persist_test_command_observation_locked(
        &self,
        inner: &mut StateInner,
        observation: TestRunCommandObservation,
    ) {
        let id = observation.execution_id.clone();
        // The previous attempt no longer owns settlement, even when this
        // write finishes synchronously or cannot queue a replacement fence.
        inner
            .test_runs
            .observation_persistence
            .0
            .lock()
            .expect("test observation mutex poisoned")
            .remove(&id);
        inner.test_runs.observations_durable.remove(&id);
        inner.test_runs.observations_failed.remove(&id);
        let before = inner.revision;
        let result = self.commit_persisted_delta_locked_with_dispatch_and_recovered_acks(inner);
        // The commit allocates its revision before attempting persistence.
        // Even a failed write publishes the factual tracking failure at that
        // revision, after its disposition is known, without a second commit
        // or a global snapshot that would make the delta redundant. A commit
        // that could not allocate a revision publishes nothing: the current
        // revision already belongs to an earlier change.
        let revision = (inner.revision != before).then_some(inner.revision);
        let mut sync_confirmed = false;
        let mut recovered_ack_runs = BTreeSet::new();
        match result {
            Ok((_, PersistDispatch::Synchronous, ack_runs)) => {
                inner.test_runs.observations_durable.insert(id);
                sync_confirmed = true;
                recovered_ack_runs = ack_runs;
            }
            Ok((_, PersistDispatch::BackgroundQueued, ack_runs)) => {
                recovered_ack_runs = ack_runs;
                // The deadline runs on the state's budget clock, which is real
                // time in production; a fixture driving these steps by hand
                // chooses a scripted one.
                let clock = inner.engram_budget_clock_snapshot();
                let (fence, waiter) = PersistFence::new_with_clock(
                    PersistFenceTarget::TestRunObservation(Box::new(observation.clone())),
                    clock.now() + Duration::from_secs(5),
                    clock,
                );
                if self
                    .persist_tx
                    .send(PersistRequest::Fence(Box::new(fence)))
                    .is_ok()
                {
                    inner
                        .test_runs
                        .observation_persistence
                        .0
                        .lock()
                        .expect("test observation mutex poisoned")
                        .insert(id, (observation.clone(), waiter));
                } else {
                    inner.test_runs.observations_failed.insert(id);
                }
            }
            Err(_) => {
                inner.test_runs.observations_failed.insert(id);
            }
        }
        // Publication remains available when durability fails: its explicit
        // failed tracking state warns the operator instead of hiding the run.
        if let Some(revision) = revision
            && let Some(row) = inner.test_run_observations.get(&observation.execution_id)
        {
            let run = test_run_public_observation(inner, row);
            self.publish_delta_locked(inner, DeltaEvent::TestRunChanged { revision, run });
        }
        if sync_confirmed {
            // A merged observation emits `TestRunChanged` under its launcher
            // card id; also reproject execution-pinned waits under this lock.
            recovered_ack_runs.insert(observation.execution_id.clone());
        }
        if !recovered_ack_runs.is_empty() {
            self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        }
        self.compact_test_runs_locked(inner);
    }

    // Receipt settlement and lifecycle reads can update many retained rows at
    // once. Persist their final images together and look up only the changed
    // rows' runs, never projecting unrelated history. Other single-row
    // observation writers retain their existing commit path.
    pub(crate) fn persist_test_run_evidence_batch_locked(
        &self,
        inner: &mut StateInner,
        observations: Vec<TestRunCommandObservation>,
        compacted: Vec<TestRunCompacted>,
    ) {
        self.persist_test_run_evidence_batch_with_compaction_locked(
            inner,
            observations,
            compacted,
            BatchCompactionMode::Inline,
        );
    }

    // A lifecycle revalidation leaves compaction selection to the idle
    // compaction step, which selects again at the revision this batch commits
    // (index.rs ticks it every 2 s), so the revalidating hold never builds
    // the full history projection that selection needs.
    pub(crate) fn persist_test_run_evidence_batch_deferring_compaction_locked(
        &self,
        inner: &mut StateInner,
        observations: Vec<TestRunCommandObservation>,
        compacted: Vec<TestRunCompacted>,
    ) {
        self.persist_test_run_evidence_batch_with_compaction_locked(
            inner,
            observations,
            compacted,
            BatchCompactionMode::DeferUnscoped,
        );
    }

    // Scanner-driven terminal retention already runs inside `refresh_test_runs_at_from`
    // immediately before its project-scoped compaction pass. Publish only the
    // changed observation summaries and let the caller's scoped pass compact the
    // affected project(s) without forcing an unscoped full-history sweep.
    pub(crate) fn persist_test_run_evidence_batch_scoped_compaction_locked(
        &self,
        inner: &mut StateInner,
        observations: Vec<TestRunCommandObservation>,
    ) {
        self.persist_test_run_evidence_batch_with_compaction_locked(
            inner,
            observations,
            Vec::new(),
            BatchCompactionMode::ScopedToCaller,
        );
    }

    fn persist_test_run_evidence_batch_with_compaction_locked(
        &self,
        inner: &mut StateInner,
        observations: Vec<TestRunCommandObservation>,
        compacted: Vec<TestRunCompacted>,
        compaction: BatchCompactionMode,
    ) {
        if observations.is_empty() && compacted.is_empty() {
            return;
        }
        if !observations.is_empty() {
            let mut pending = inner
                .test_runs
                .observation_persistence
                .0
                .lock()
                .expect("test observation mutex poisoned");
            for row in &observations {
                pending.remove(&row.execution_id);
                inner
                    .test_runs
                    .observations_durable
                    .remove(&row.execution_id);
                inner
                    .test_runs
                    .observations_failed
                    .remove(&row.execution_id);
            }
        }
        for row in &compacted {
            inner
                .test_runs
                .compactions_revalidating
                .insert(row.summary.run_id.clone());
        }
        // Live observation saves have a visible revision, including on write
        // failure. A compacted-only proof save remains private until its delta.
        let mut first_revision = None;
        let mut recovered_ack_runs = BTreeSet::new();
        let dispatch = if observations.is_empty() {
            match self.persist_internal_locked_with_dispatch_and_recovered_acks(inner) {
                Ok((dispatch, ack_runs)) => {
                    recovered_ack_runs = ack_runs;
                    Some(dispatch)
                }
                Err(_) => None,
            }
        } else {
            let before = inner.revision;
            let result = self.commit_persisted_delta_locked_with_dispatch_and_recovered_acks(inner);
            // The commit allocates its revision before it persists, so a failed
            // write still owns that revision; a failed allocation owns none and
            // must never republish the revision already in use.
            first_revision = (inner.revision != before).then_some(inner.revision);
            match result {
                Ok((_, dispatch, ack_runs)) => {
                    recovered_ack_runs = ack_runs;
                    Some(dispatch)
                }
                Err(_) => None,
            }
        };
        let mut ids = Vec::with_capacity(observations.len());
        let mut sync_confirmed_ids = Vec::new();
        for row in observations {
            let id = row.execution_id.clone();
            ids.push(id.clone());
            match dispatch {
                Some(PersistDispatch::Synchronous) => {
                    inner.test_runs.observations_durable.insert(id.clone());
                    sync_confirmed_ids.push(id);
                }
                Some(PersistDispatch::BackgroundQueued) => {
                    // The same budget clock as a single observation's fence.
                    let clock = inner.engram_budget_clock_snapshot();
                    let (fence, waiter) = PersistFence::new_with_clock(
                        PersistFenceTarget::TestRunObservation(Box::new(row.clone())),
                        clock.now() + Duration::from_secs(5),
                        clock,
                    );
                    if self
                        .persist_tx
                        .send(PersistRequest::Fence(Box::new(fence)))
                        .is_ok()
                    {
                        inner
                            .test_runs
                            .observation_persistence
                            .0
                            .lock()
                            .expect("test observation mutex poisoned")
                            .insert(id, (row, waiter));
                    } else {
                        inner.test_runs.observations_failed.insert(id);
                    }
                }
                None => {
                    inner.test_runs.observations_failed.insert(id);
                }
            }
        }
        for row in &compacted {
            match dispatch {
                Some(PersistDispatch::Synchronous) => {
                    inner
                        .test_runs
                        .compactions_durable
                        .insert(row.summary.run_id.clone());
                    inner
                        .test_runs
                        .compactions_revalidating
                        .remove(&row.summary.run_id);
                }
                Some(PersistDispatch::BackgroundQueued) => {
                    self.queue_test_run_compaction_fence(inner, row.clone());
                }
                None => {}
            }
        }
        if !ids.is_empty() {
            for run in test_run_changed_observation_summaries(inner, &ids) {
                // Global deltas need distinct revisions: same-revision rows
                // are discarded by clients. Only the first emits a persist
                // dispatch; later revisions use the existing delta allocator,
                // including its post-shutdown synchronous durability fallback.
                let revision = match first_revision.take() {
                    Some(revision) => Some(revision),
                    None => {
                        // A stopped worker's synchronous save can fail after
                        // this row's revision was allocated: publish the
                        // row's summary there all the same. A row merged into
                        // its artifact publishes the artifact card, which lists
                        // the row in failedObservationIds; its registration
                        // tracking still describes the registration.
                        let before = inner.revision;
                        let _ = self.commit_delta_locked(inner);
                        (inner.revision != before).then_some(inner.revision)
                    }
                };
                if let Some(revision) = revision {
                    self.publish_delta_locked(inner, DeltaEvent::TestRunChanged { revision, run });
                }
            }
        }
        for run_id in &sync_confirmed_ids {
            // Synchronous fallback writes never queue a background fence;
            // reproject waits pinned to merged execution ids under this lock.
            recovered_ack_runs.insert(run_id.clone());
        }
        if !recovered_ack_runs.is_empty() {
            self.publish_session_waits_for_runs_locked(inner, &recovered_ack_runs);
        }
        for row in compacted {
            self.publish_test_run_compact_risk_locked(inner, &row);
        }
        match compaction {
            BatchCompactionMode::Inline => self.compact_test_runs_locked(inner),
            BatchCompactionMode::DeferUnscoped => {
                // Force the next idle step to select, even where this batch
                // published no revision of its own (a compacted-only proof).
                inner.test_runs.compaction_examined_revision = None;
            }
            BatchCompactionMode::ScopedToCaller => {}
        }
    }

    pub(crate) fn step_test_command_observation_persistence(&self) {
        self.step_test_command_observation_persistence_with_probe(
            #[cfg(test)]
            || {},
        );
    }

    pub(crate) fn step_test_command_observation_persistence_with_probe(
        &self,
        #[cfg(test)] after_probe: impl FnOnce(),
    ) {
        let (monitored, unclassified, native, pending, fences) = {
            let mut guard = self.inner.lock().expect("state mutex poisoned");
            let inner = &mut *guard;
            let index = &mut inner.test_runs;
            let cursors = &mut index.observation_cursors;
            let monitored: Vec<_> = inner
                .test_run_observations
                .index()
                .monitored_after(cursors.monitored.as_deref())
                .take(TEST_RUN_OBSERVATION_PAGE_SIZE)
                .cloned()
                .collect();
            cursors.monitored = test_run_observation_page_end(&monitored);
            let unclassified = test_run_observation_map_page(
                &index.unclassified_commands,
                &mut cursors.unclassified,
            );
            let native =
                test_run_observation_map_page(&index.declared_executions, &mut cursors.native)
                    .into_iter()
                    .map(|id| {
                        let job = index.declared_executions[&id].clone();
                        (id, job)
                    })
                    .collect::<Vec<_>>();
            let pending = index.observation_persistence.clone();
            let fences = {
                let rows = pending.0.lock().expect("test observation mutex poisoned");
                test_run_observation_map_page(&rows, &mut cursors.fences)
                    .into_iter()
                    .map(|id| {
                        let waiter = rows[&id].1.clone();
                        (id, waiter)
                    })
                    .collect::<Vec<_>>()
            };
            (monitored, unclassified, native, pending, fences)
        };

        let candidates = (
            monitored.len(),
            unclassified.len(),
            native.len(),
            fences.len(),
        );
        if candidates == (0, 0, 0, 0) {
            return;
        }
        let native_jobs = native
            .into_iter()
            .filter_map(|(id, execution)| {
                let (session, observation) = {
                    let job = match execution.try_lock() {
                        Ok(job) => job,
                        // A busy job remains live and can be checked on the next pass.
                        Err(std::sync::TryLockError::WouldBlock) => return None,
                        Err(std::sync::TryLockError::Poisoned(error)) => {
                            panic!("native execution mutex poisoned: {error}")
                        }
                    };
                    (
                        job.reservation.session_id.clone(),
                        job.reservation.execution_id.clone(),
                    )
                };
                Some((id, execution, session, observation))
            })
            .collect::<Vec<_>>();
        let completed: Vec<_> = fences
            .into_iter()
            .filter_map(|(id, waiter)| {
                let result = waiter.wait_until(waiter.now())?;
                Some((id, waiter, result))
            })
            .collect();
        let completed_count = completed.len();
        #[cfg(test)]
        after_probe();

        let (repairs, settled, obsolete, runtime_lookups) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let mut runtimes = HashMap::new();
            let mut obsolete = 0;
            for id in unclassified {
                if inner
                    .test_runs
                    .unclassified_commands
                    .get(&id)
                    .is_some_and(|pending| {
                        !test_run_observation_runtime_matches(
                            &inner,
                            &mut runtimes,
                            &pending.origin.session_id,
                            pending.origin.runtime_identity.as_deref(),
                        )
                    })
                {
                    inner.test_runs.unclassified_commands.remove(&id);
                    obsolete += 1;
                }
            }
            // Keep a native job only while its original runtime can report
            // END. A replaced job at the same key belongs to its new owner.
            for (id, execution, session, observation) in native_jobs {
                if inner
                    .test_runs
                    .declared_executions
                    .get(&id)
                    .is_some_and(|current| Arc::ptr_eq(current, &execution))
                    && inner
                        .test_run_observations
                        .get(&observation)
                        .is_none_or(|row| {
                            row.summary.ended_at.is_some()
                                || !test_run_observation_runtime_matches(
                                    &inner,
                                    &mut runtimes,
                                    &session,
                                    row.runtime_identity.as_deref(),
                                )
                        })
                {
                    inner.test_runs.declared_executions.remove(&id);
                    obsolete += 1;
                }
            }
            let mut repairs = Vec::new();
            for id in monitored {
                let Some(row) = inner.test_run_observations.get(&id) else {
                    continue;
                };
                // The live row may have settled or been replaced since the
                // page was selected. Recheck the original repair predicates.
                let stale = row.awaiting_runtime_report()
                    && !test_run_observation_runtime_matches(
                        &inner,
                        &mut runtimes,
                        row.summary.owner_session_id.as_deref().unwrap_or(""),
                        row.runtime_identity.as_deref(),
                    );
                if !stale && !row.has_unconfirmed_launch() {
                    continue;
                }
                if let Some(row) = inner.test_run_observations.update(&id, |row| {
                    if stale {
                        row.summary.state = TestRunState::Unknown;
                        row.summary.interrupted = true;
                        row.monitoring_interrupted_at = Some(test_run_timestamp());
                        row.summary.error = Some("Provider runtime ended or changed before reporting this execution's terminal status.".to_owned());
                    } else {
                        test_run_observation_launch_unconfirmed(row);
                    }
                    row.clone()
                }) {
                    repairs.push(row);
                }
            }
            let repair_count = repairs.len();
            self.persist_test_run_evidence_batch_deferring_compaction_locked(
                &mut inner,
                repairs,
                Vec::new(),
            );

            let mut settled = Vec::new();
            let mut affected_wait_run_ids = BTreeSet::new();
            if !completed.is_empty() {
                let mut pending = pending.0.lock().expect("test observation mutex poisoned");
                for (id, waiter, result) in completed {
                    // A newer write can replace even an identical row's
                    // fence while the old waiter is being polled off-lock.
                    if !pending.get(&id).is_some_and(|(_, current)| {
                        Arc::ptr_eq(&current.completion, &waiter.completion)
                    }) {
                        continue;
                    }
                    let (expected, _) = pending.remove(&id).expect("same fence checked above");
                    match inner.test_run_observations.get(&id).cloned() {
                        Some(live_row) if live_row == expected => {}
                        Some(live_row) => {
                            record_observation_compaction_projects_locked(&mut inner, &expected);
                            record_observation_compaction_projects_locked(&mut inner, &live_row);
                            continue;
                        }
                        None => {
                            record_observation_compaction_projects_locked(&mut inner, &expected);
                            continue;
                        }
                    }
                    if result.is_ok() {
                        inner.test_runs.observations_durable.insert(id.clone());
                        affected_wait_run_ids.insert(id.clone());
                    } else {
                        inner.test_runs.observations_failed.insert(id.clone());
                    }
                    record_observation_compaction_projects_locked(&mut inner, &expected);
                    settled.push(id);
                }
            }
            // Coalesce confirmed execution ids, canonical launcher run ids, and
            // any recovered verification ACKs across the page so pending wait
            // owners are scanned and reprojected once under this state lock.
            for run in test_run_changed_observation_summaries(&inner, &settled) {
                if let Ok((revision, recovered_ack_runs)) = self.commit_delta_locked_raw(&mut inner)
                {
                    affected_wait_run_ids.extend(recovered_ack_runs);
                    if !inner.test_runs.transport_batch_pending
                        && !crate::session_waits::observation_write_unconfirmed(&inner, &run.run_id)
                    {
                        affected_wait_run_ids.insert(run.run_id.clone());
                    }
                    self.publish_test_run_delta_deferring_waits_locked(
                        &inner,
                        DeltaEvent::TestRunChanged { revision, run },
                    );
                }
            }
            self.publish_session_waits_for_runs_locked(&inner, &affected_wait_run_ids);
            (repair_count, settled.len(), obsolete, runtimes.len())
        };
        if repairs + settled + obsolete + completed_count > 0 {
            let (monitored, unclassified, native, fences) = candidates;
            eprintln!(
                "test runs> observation persistence | capture monitored={monitored} unclassified={unclassified} native={native} fences={fences} | probe completed={completed_count} | apply repairs={repairs} settled={settled} obsolete={obsolete} runtimeLookups={runtime_lookups}"
            );
        }
    }
}

fn record_observation_compaction_projects_locked(
    inner: &mut StateInner,
    row: &TestRunCommandObservation,
) {
    let mut projects = HashSet::new();
    collect_observation_compaction_projects_locked(inner, row, &mut projects);
    inner.test_runs.pending_compaction_projects.extend(projects);
}

pub(crate) fn collect_observation_compaction_projects_locked(
    inner: &StateInner,
    row: &TestRunCommandObservation,
    target: &mut HashSet<Option<String>>,
) {
    let is_terminal = matches!(
        row.summary.state,
        TestRunState::Passed | TestRunState::Failed
    ) && row.summary.ended_at.is_some();
    let Some(artifact) = &row.artifact else {
        // An artifact-free non-terminal observation cannot enter the terminal
        // compaction population or merge into a launcher run.
        if is_terminal {
            target.insert(row.summary.project_id.clone());
        }
        return;
    };
    if !is_terminal && row.evidence.is_empty() {
        return;
    }
    if let Some(entry) = inner.test_runs.entries.with_run_id(&artifact.run_id).next() {
        // Resolve the canonical effective project (registration authority
        // before scanner discovery) instead of blindly queuing an overridden
        // overlapping worktree's discovered project.
        target.insert(test_run_effective_project_id(inner, entry));
    } else if let Some(reg) = inner.test_run_registrations.get(&artifact.run_id) {
        target.insert(reg.project_id.clone());
    } else if let Some(compacted) = inner.test_run_compacted.get(&artifact.run_id) {
        target.insert(compacted.summary.project_id.clone());
    }
    // Queue the observation's own project only when it remains standalone in
    // the compaction population (not merged into its canonical artifact run).
    if is_terminal && test_run_compaction_summary(inner, &row.execution_id).is_some() {
        target.insert(row.summary.project_id.clone());
    }
}

fn test_run_changed_observation_summaries(
    inner: &StateInner,
    ids: &[String],
) -> Vec<TestRunSummary> {
    // One targeted view over the current batch, with no unrelated history.
    let mut index = TestRunIdentityIndex::new(inner);
    ids.iter()
        .filter_map(|id| {
            inner
                .test_run_observations
                .get(id)
                .map(|row| index.changed_row(id, row))
        })
        .collect()
}

pub(crate) fn test_run_public_observation(
    inner: &StateInner,
    row: &TestRunCommandObservation,
) -> TestRunSummary {
    let runs = test_run_summaries_locked(inner);
    runs.iter()
        .find(|run| run.run_id == row.execution_id)
        .cloned()
        .or_else(|| {
            row.artifact.as_ref().and_then(|artifact| {
                runs.into_iter().find(|run| {
                    run.run_id == artifact.run_id
                        && test_run_path_key(&run.run_dir)
                            == test_run_path_key(&artifact.run_directory)
                })
            })
        })
        .unwrap_or_else(|| test_run_observation_summary(inner, row))
}

pub(crate) fn test_run_observation_risk(
    inner: &impl TestRunProjectionSource,
    row: &TestRunCommandObservation,
    durable: bool,
) -> Option<bool> {
    let risk = if !row.evidence.is_empty() {
        test_run_evidence_impact(inner, row)
    } else {
        (test_run_final_unbound_valid(row)
            || (row.summary.ended_at.is_none()
                && !row.launch_only
                && row.artifact.is_none()
                && row.validated_unbound
                && row.runtime_identity.is_some()
                && row.monitoring_interrupted_at.is_none()))
        .then_some(false)
    };
    if risk == Some(false) && !durable {
        None
    } else {
        risk
    }
}

pub(crate) fn test_run_observation_summary(
    inner: &impl TestRunProjectionSource,
    row: &TestRunCommandObservation,
) -> TestRunSummary {
    let mut summary = row.summary.clone();
    summary.registration.registration_state = Some("hostObserved".to_owned());
    summary.registration.tracking_provenances = vec!["hostObserved".to_owned()];
    summary.registration.start_time_origin = Some("hostCommandStart".to_owned());
    summary.registration.initiating_session_id = summary.owner_session_id.clone();
    summary.registration.bound_work_ids = row
        .work_binding
        .iter()
        .map(|binding| binding.work_id.clone())
        .collect();
    summary.registration.monitoring_interrupted_at = row.monitoring_interrupted_at.clone();
    summary.registration.observed_at = Some(row.observed_at.clone());
    summary.registration.artifact_locations = row.declared_artifact.iter().cloned().collect();
    summary.registration.verification_record_ids = row
        .evidence
        .iter()
        .filter_map(|association| association.verification_record_id.clone())
        .collect();
    summary.registration.source_fingerprints = row
        .evidence
        .iter()
        .map(|association| test_run_source_summary(&association.source_basis))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    summary.registration.tracking_durability = Some(
        if inner
            .projection_index()
            .observations_failed
            .contains(&row.execution_id)
        {
            "failed"
        } else if inner
            .projection_index()
            .observations_durable
            .contains(&row.execution_id)
        {
            "durable"
        } else {
            "pending"
        }
        .to_owned(),
    );
    summary.registration.restart_would_void_evidence = test_run_observation_risk(
        inner,
        row,
        inner
            .projection_index()
            .observations_durable
            .contains(&row.execution_id),
    );
    summary.registration.restart_evidence_reason =
        "Provider execution observed; exact verification settlement is not yet correlated."
            .to_owned();
    if row.evidence.is_empty() && summary.registration.restart_would_void_evidence == Some(false) {
        summary.registration.restart_evidence_reason = if test_run_final_unbound_valid(row) {
            "Final host proof confirms no work binding or outstanding verification report."
        } else {
            "Current host observation validates an execution without work tracking."
        }
        .to_owned();
    }
    if !row.evidence.is_empty() {
        summary.registration.bound_work_ids = row
            .evidence
            .iter()
            .map(|association| association.binding.work_id.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        summary.registration.restart_evidence_reason = match summary.registration.restart_would_void_evidence {
            Some(true) => "Exact test verification is pending settlement or its associated work lifecycle has not completed.",
            Some(false) => "Every exact verification association is terminal and each passing lifecycle has a validated canonical completion.",
            None => "Evidence correlation or its durability must be revalidated.",
        }.to_owned();
    }
    summary
}

// Whether command observation `row` is exactly associated with launcher run
// `run`: same owner and worktree, an artifact naming this run and its
// directory, and a positive terminal-digest or immutable-request match. Also
// used by the handoff ledger to find a run's credited observations.
pub(crate) fn test_run_observation_matches_run(
    inner: &impl TestRunProjectionSource,
    run: &TestRunSummary,
    disk: Option<&TestRunDisk>,
    row: &TestRunCommandObservation,
) -> bool {
    #[cfg(test)]
    TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.set(count.get() + 1));
    row.artifact.as_ref().is_some_and(|artifact| {
        run.owner_session_id == row.summary.owner_session_id
            && inner
                .projection_registrations()
                .get(&run.run_id)
                .or_else(|| {
                    inner
                        .projection_compacted()
                        .get(&run.run_id)?
                        .registration
                        .as_ref()
                })
                .is_none_or(|registration| registration.permits_execution(&row.execution_id))
            && test_run_path_key(&run.worktree) == test_run_path_key(&row.summary.worktree)
            && artifact.run_id == run.run_id
            && test_run_path_key(&artifact.run_directory) == test_run_path_key(&run.run_dir)
            && if let Some(digest) = &artifact.terminal_digest {
                test_run_terminal_digest_matches(run.detail_version.as_deref(), digest)
            } else {
                artifact.request_identity.as_ref().is_some_and(|identity| {
                    disk.is_some_and(|disk| disk.request_identity.as_ref() == Some(identity))
                        || (disk.is_none()
                            && inner.projection_compacted().get(&run.run_id).is_some_and(
                                |retained| retained.request_identity.as_ref() == Some(identity),
                            ))
                })
            }
    })
}

// Shared by the scanner's SSE summary and fresh API/snapshot projection.
// Only positive immutable-request or terminal-digest matches suppress an
// observation row. All inputs here are already read; no filesystem I/O.
pub(crate) fn test_run_enrich_artifact_summary(
    inner: &StateInner,
    run: &mut TestRunSummary,
    disk: Option<&TestRunDisk>,
) -> HashSet<String> {
    let observations: Vec<_> = inner
        .test_run_observations
        .index()
        .artifact_run(&run.run_id)
        .filter_map(|key| inner.test_run_observations.get(key))
        .collect();
    test_run_enrich_artifact_summary_from_observations(inner, run, disk, observations)
}

pub(crate) fn test_run_enrich_artifact_summary_from_observations<'a>(
    inner: &impl TestRunProjectionSource,
    run: &mut TestRunSummary,
    disk: Option<&TestRunDisk>,
    observations: impl IntoIterator<Item = &'a TestRunCommandObservation>,
) -> HashSet<String> {
    let mut merged = HashSet::new();
    let associations: Vec<_> = observations
        .into_iter()
        .filter(|row| test_run_observation_matches_run(inner, run, disk, row))
        .collect();
    if associations.is_empty() {
        return merged;
    }
    // A discovery-only artifact is superseded by exact report proof. A
    // registered launch additionally requires coverage of its captured
    // binding; another lifecycle cannot discharge that association.
    let base_covered = inner
        .projection_registrations()
        .get(&run.run_id)
        .is_none_or(|registration| {
            registration.validated_unbound
                && registration.work_binding.is_none()
                && (registration.monitoring_interrupted_at.is_none()
                    || associations
                        .iter()
                        .any(|row| test_run_final_unbound_valid(row)))
                || registration
                    .authority_store
                    .as_ref()
                    .zip(registration.work_binding.as_ref())
                    .is_some_and(|(store, binding)| {
                        associations
                            .iter()
                            .flat_map(|row| &row.evidence)
                            .any(|association| {
                                &association.store == store
                                    && association.binding.root_execution_id
                                        == binding.root_execution_id
                                    && association.binding.work_id == binding.work_id
                                    && association.binding.run_id == binding.run_id
                                    && association.binding.claim_id == binding.claim_id
                            })
                    })
        });
    let mut positive = run.registration.restart_would_void_evidence == Some(true);
    let mut unknown = !base_covered;
    let mut failed_observations = Vec::new();
    for row in associations {
        merged.insert(row.execution_id.clone());
        let observed = test_run_observation_summary(inner, row);
        if observed.registration.tracking_durability.as_deref() == Some("failed") {
            failed_observations.push(row.execution_id.clone());
        }
        positive |= observed.registration.restart_would_void_evidence == Some(true);
        unknown |= observed.registration.restart_would_void_evidence.is_none();
        run.registration
            .tracking_provenances
            .extend(observed.registration.tracking_provenances);
        run.registration
            .artifact_locations
            .extend(observed.registration.artifact_locations);
        if run.registration.observed_at.is_none() {
            run.registration.observed_at = observed.registration.observed_at;
        }
        // Without evidence the observation describes the runner's claim,
        // which may belong to another worktree. Keep that hint only for
        // discovered artifacts with no registration of their own.
        if !row.evidence.is_empty()
            || run.registration.registration_state.as_deref() == Some("discovered")
        {
            run.registration
                .bound_work_ids
                .extend(observed.registration.bound_work_ids);
        }
        run.registration
            .verification_record_ids
            .extend(observed.registration.verification_record_ids);
        run.registration
            .source_fingerprints
            .extend(observed.registration.source_fingerprints);
    }
    run.registration.bound_work_ids.sort();
    run.registration.bound_work_ids.dedup();
    run.registration.tracking_provenances.sort();
    run.registration.tracking_provenances.dedup();
    run.registration.artifact_locations.sort();
    run.registration.artifact_locations.dedup();
    run.registration.verification_record_ids.sort();
    run.registration.verification_record_ids.dedup();
    run.registration.source_fingerprints.sort();
    run.registration.source_fingerprints.dedup();
    run.registration.superseded_run_ids = merged.iter().cloned().collect();
    run.registration.superseded_run_ids.sort();
    failed_observations.sort();
    failed_observations.dedup();
    run.registration.failed_observation_ids = failed_observations;
    run.registration.restart_would_void_evidence = if positive {
        Some(true)
    } else if unknown {
        None
    } else {
        Some(false)
    };
    run.registration.restart_evidence_reason = match run.registration.restart_would_void_evidence {
            Some(true) => "At least one exact run/check association is still awaiting settlement or lifecycle completion.",
            Some(false) => "All exact run/check associations are settled and each passing work lifecycle is completed.",
            None => "At least one run/check association remains unknown or requires revalidation.",
        }.to_owned();
    merged
}

pub(crate) fn test_run_artifact_fallback(
    inner: &StateInner,
    run_id: &str,
) -> Option<TestRunSummary> {
    let target_run_id = inner
        .test_run_registrations
        .get(run_id)
        .map_or(run_id, |row| row.run_id.as_str());
    let observations = inner
        .test_run_observations
        .index()
        .artifact_run(target_run_id)
        .filter_map(|key| inner.test_run_observations.get(key))
        .inspect(|_| {
            #[cfg(test)]
            TEST_RUN_FALLBACK_OBSERVATION_VISITS.with(|count| count.set(count.get() + 1));
        });
    test_run_artifact_fallback_from_observations(inner, run_id, observations, |id| {
        inner.test_runs.entries.with_run_id(id).next().is_some()
    })
}

/// `indexed(run_id)` answers whether the run is an indexed entry, as
/// `test_run_compact_is_installed_with` takes it.
fn test_run_artifact_fallback_from_observations<'a>(
    inner: &impl TestRunProjectionSource,
    run_id: &str,
    observations: impl IntoIterator<Item = &'a TestRunCommandObservation>,
    indexed: impl FnOnce(&str) -> bool,
) -> Option<TestRunSummary> {
    let run = if let Some(row) = inner.projection_registrations().get(run_id) {
        test_run_registered_fallback_from_observations(inner, row, observations)
    } else {
        let row = inner.projection_compacted().get(run_id)?;
        if (row.compacted && test_run_compact_is_installed_with(inner, row, indexed))
            || inner.projection_has_observation(run_id)
        {
            return None;
        }
        if row.compacted {
            row.summary.clone()
        } else {
            test_run_compacted_summary(inner, row)
        }
    };
    Some(test_run_unavailable_artifact(run))
}

// The same selection as the full history projection for one compaction
// identity. Completing one fence must not rebuild every unrelated summary.
// Candidate filtering is not proof: exact matching and risk are still fresh.
pub(crate) fn test_run_compaction_summary(
    inner: &StateInner,
    run_id: &str,
) -> Option<TestRunSummary> {
    // Artifact-run index candidates, in map key order; the predicate stays.
    fn artifact_observations<'a>(
        inner: &'a StateInner,
        target_id: &'a str,
    ) -> impl Iterator<Item = &'a TestRunCommandObservation> {
        inner
            .test_run_observations
            .index()
            .artifact_run(target_id)
            .map(|key| &inner.test_run_observations[key])
            .filter(move |row| {
                row.artifact
                    .as_ref()
                    .is_some_and(|artifact| artifact.run_id == target_id)
            })
    }
    let artifact = if let Some(entry) = inner.test_runs.entries.with_run_id(run_id).next() {
        let mut run = entry.summary.clone();
        run.registration = test_run_registration_view_from_observations(
            inner,
            &entry.disk,
            artifact_observations(inner, run_id),
        );
        run.project_id = test_run_effective_project_id(inner, entry);
        test_run_enrich_artifact_summary_from_observations(
            inner,
            &mut run,
            Some(&entry.disk),
            artifact_observations(inner, run_id),
        );
        Some(run)
    } else {
        test_run_artifact_fallback_from_observations(
            inner,
            run_id,
            artifact_observations(inner, run_id),
            |id| inner.test_runs.entries.with_run_id(id).next().is_some(),
        )
        .map(|mut run| {
            test_run_enrich_artifact_summary_from_observations(
                inner,
                &mut run,
                None,
                artifact_observations(inner, run_id),
            );
            run
        })
    };
    if artifact.is_some() {
        return artifact;
    }
    let row = inner.test_run_observations.get(run_id)?;
    if let Some(artifact) = &row.artifact {
        // An observation merged into an artifact is absent from full summaries.
        // Artifact ids are distinct from execution ids; do not recurse through
        // an arbitrary user-supplied/corrupt observation association chain.
        let indexed = inner.test_runs.entries.with_run_id(&artifact.run_id).next();
        let target = indexed.map(|entry| entry.summary.clone()).or_else(|| {
            test_run_artifact_fallback_from_observations(
                inner,
                &artifact.run_id,
                artifact_observations(inner, &artifact.run_id),
                |id| inner.test_runs.entries.with_run_id(id).next().is_some(),
            )
        });
        if target.as_ref().is_some_and(|run| {
            test_run_observation_matches_run(
                inner,
                run,
                indexed.map(|entry| entry.disk.as_ref()),
                row,
            )
        }) {
            return None;
        }
    }
    Some(test_run_observation_summary(inner, row))
}

pub(crate) fn test_run_full_summaries_locked(inner: &StateInner) -> Vec<TestRunSummary> {
    #[cfg(test)]
    TEST_RUN_LOCKED_FULL_SUMMARIES.with(|count| count.set(count.get() + 1));
    test_run_project_history(inner, false)
}

// Shared canonical merge for internal consumers and complete on-demand
// history. The complete view includes installed minimal retained identities
// before association merging, so their execution aliases cannot reappear.
pub(crate) fn test_run_project_history(
    inner: &impl TestRunProjectionSource,
    complete: bool,
) -> Vec<TestRunSummary> {
    #[cfg(test)]
    TEST_TEST_RUN_FULL_PROJECTIONS.with(|count| count.set(count.get() + 1));
    let projection = TestRunProjection::new(inner);
    let mut runs = inner.projection_index().summaries();
    // Cached summaries cannot serve an old 'safe' value after lifecycle changes.
    for run in &mut runs {
        if let Some(entry) = projection.entries.get(run.run_id.as_str()) {
            run.registration = test_run_registration_view_from_observations(
                inner,
                &entry.disk,
                projection.observations(&run.run_id).iter().copied(),
            );
            run.project_id = test_run_effective_project_id(inner, entry);
        }
    }
    let retained: std::collections::BTreeSet<_> = inner
        .projection_registrations()
        .keys()
        .chain(inner.projection_compacted().keys())
        .collect();
    runs.extend(retained.into_iter().filter_map(|id| {
        if !projection.entries.contains_key(id.as_str()) {
            if complete {
                if let Some(row) = inner.projection_compacted().get(id).filter(|row| {
                    test_run_compact_is_installed_with(inner, row, |id| {
                        projection.entries.contains_key(id)
                    })
                }) {
                    return Some(test_run_compacted_summary(inner, row));
                }
            }
            test_run_artifact_fallback_from_observations(
                inner,
                id,
                projection.observations(id).iter().copied(),
                |id| projection.entries.contains_key(id),
            )
        } else {
            None
        }
    }));
    let mut merged = HashSet::new();
    for run in &mut runs {
        let disk = projection
            .entries
            .get(run.run_id.as_str())
            .map(|entry| entry.disk.as_ref());
        let observations = projection.observations(&run.run_id);
        merged.extend(test_run_enrich_artifact_summary_from_observations(
            inner,
            run,
            disk,
            observations.iter().copied(),
        ));
    }
    runs.extend(
        inner
            .projection_observations()
            .values()
            .filter(|row| !merged.contains(&row.execution_id))
            .map(|row| test_run_observation_summary(inner, row)),
    );
    runs.sort_by(|left, right| {
        right
            .started_at
            .cmp(&left.started_at)
            .then_with(|| left.run_id.cmp(&right.run_id))
    });
    runs
}

// Per-batch candidate selection over the maintained history indexes, dropped
// with the hold. It builds nothing from whole history: each run id queries its
// own buckets, in the maps' key order (entries in their vector order). It only
// narrows which rows each run id visits: every candidate still passes the full
// projection's own predicates, and each identity's runs are built once per
// batch however many rows share it.
struct TestRunIdentityIndex<'a> {
    inner: &'a StateInner,
    artifact_runs: HashMap<String, (Vec<TestRunSummary>, HashSet<String>)>,
}

impl<'a> TestRunIdentityIndex<'a> {
    fn new(inner: &'a StateInner) -> Self {
        Self {
            inner,
            artifact_runs: HashMap::new(),
        }
    }

    fn counted<T>(candidates: Vec<T>) -> Vec<T> {
        #[cfg(test)]
        TEST_TEST_RUN_IDENTITY_CANDIDATES.with(|count| count.set(count.get() + candidates.len()));
        candidates
    }

    /// The indexed entries with this run id, in vector order.
    fn entries(&self, run_id: &str) -> Vec<&'a TestRunEntry> {
        Self::counted(self.inner.test_runs.entries.with_run_id(run_id).collect())
    }

    fn has_entry(&self, run_id: &str) -> bool {
        self.inner
            .test_runs
            .entries
            .with_run_id(run_id)
            .next()
            .is_some()
    }

    /// Live rows whose artifact carries this run id, in key order.
    fn artifact_rows(&self, run_id: &str) -> Vec<&'a TestRunCommandObservation> {
        let rows = &self.inner.test_run_observations;
        Self::counted(
            rows.index()
                .artifact_run(run_id)
                .filter_map(|key| rows.get(key))
                .collect(),
        )
    }

    /// Live rows whose summary carries this run id, in key order.
    fn summary_rows(&self, run_id: &str) -> Vec<&'a TestRunCommandObservation> {
        let rows = &self.inner.test_run_observations;
        Self::counted(
            rows.index()
                .summary_run(run_id)
                .filter_map(|key| rows.get(key))
                .collect(),
        )
    }

    /// Retained fallback keys whose fallback carries this run id, in key
    /// order. A fallback carries its row's own run id, not necessarily its
    /// key; a registration decides any key it shares with a compaction, even
    /// one whose registration carries a different run id.
    fn retained_keys(&self, run_id: &str) -> std::collections::BTreeSet<&'a String> {
        let registrations = &self.inner.test_run_registrations;
        let compacted = &self.inner.test_run_compacted;
        let keys: Vec<_> = registrations
            .index()
            .run(run_id)
            .chain(
                compacted
                    .index()
                    .summary_run(run_id)
                    .filter(|key| !registrations.contains_key(key.as_str())),
            )
            .collect();
        Self::counted(keys).into_iter().collect()
    }

    /// Compacted proofs whose summary carries this run id, in key order.
    fn compacted(&self, run_id: &str) -> Vec<&'a TestRunCompacted> {
        let compacted = &self.inner.test_run_compacted;
        Self::counted(
            compacted
                .index()
                .summary_run(run_id)
                .filter_map(|key| compacted.get(key))
                .collect(),
        )
    }

    // The artifact runs that test_run_full_summaries_locked builds for one run
    // id, before observation summaries: indexed entries, then retained
    // fallbacks in key order, each enriched exactly as there, with the
    // execution ids they merge.
    fn artifact_runs(&mut self, run_id: &str) -> &(Vec<TestRunSummary>, HashSet<String>) {
        if !self.artifact_runs.contains_key(run_id) {
            let built = self.build_artifact_runs(run_id);
            self.artifact_runs.insert(run_id.to_owned(), built);
        }
        &self.artifact_runs[run_id]
    }

    fn build_artifact_runs(&self, run_id: &str) -> (Vec<TestRunSummary>, HashSet<String>) {
        let inner = self.inner;
        let observations = self.artifact_rows(run_id);
        let indexed = self.entries(run_id);
        let first = indexed.first().copied();
        let mut runs: Vec<_> = first
            .into_iter()
            .flat_map(|first| {
                indexed
                    .iter()
                    .map(|entry| {
                        let mut run = entry.summary.clone();
                        run.registration = test_run_registration_view_from_observations(
                            inner,
                            &first.disk,
                            observations.iter().copied(),
                        );
                        run.project_id = test_run_effective_project_id(inner, first);
                        run
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        for key in self.retained_keys(run_id) {
            if self.has_entry(key) {
                continue;
            }
            let rows = if key.as_str() == run_id {
                observations.clone()
            } else {
                self.artifact_rows(key)
            };
            if let Some(run) =
                test_run_artifact_fallback_from_observations(inner, key, rows, |id| {
                    self.has_entry(id)
                })
            {
                if run.run_id == run_id {
                    runs.push(run);
                }
            }
        }
        let mut merged = HashSet::new();
        for run in &mut runs {
            merged.extend(test_run_enrich_artifact_summary_from_observations(
                inner,
                run,
                first.map(|entry| entry.disk.as_ref()),
                observations.iter().copied(),
            ));
        }
        (runs, merged)
    }

    // The elements of test_run_summaries_locked(inner) whose run id is
    // `run_id`, in the same order. An observation is merged only by runs of
    // its own artifact's id, so its artifact runs decide it.
    fn identity(&mut self, run_id: &str) -> Vec<TestRunSummary> {
        let inner = self.inner;
        let mut runs = self.artifact_runs(run_id).0.clone();
        for row in self.summary_rows(run_id) {
            let merged = row.artifact.as_ref().is_some_and(|artifact| {
                self.artifact_runs(&artifact.run_id)
                    .1
                    .contains(&row.execution_id)
            });
            if !merged {
                runs.push(test_run_observation_summary(inner, row));
            }
        }
        test_run_sort_by_start(&mut runs);
        // Compacted summaries appear only for identities the full list lacks.
        if runs.is_empty() {
            runs.extend(
                self.compacted(run_id)
                    .into_iter()
                    .filter(|row| test_run_compact_is_installed(inner, row))
                    .map(|row| test_run_compacted_summary(inner, row))
                    .filter(|run| run.registration.restart_would_void_evidence != Some(false)),
            );
            test_run_sort_by_start(&mut runs);
        }
        runs
    }

    // The run a changed observation row publishes: the first run of the full
    // list with the row's execution id, else the first with its artifact's
    // run id and run directory, else the row itself; the full list's first
    // match, from only those identities' summaries.
    fn changed_row(&mut self, id: &str, row: &TestRunCommandObservation) -> TestRunSummary {
        self.identity(id)
            .into_iter()
            .next()
            .or_else(|| {
                row.artifact.as_ref().and_then(|artifact| {
                    let directory = test_run_path_key(&artifact.run_directory);
                    self.identity(&artifact.run_id)
                        .into_iter()
                        .find(|run| test_run_path_key(&run.run_dir) == directory)
                })
            })
            .unwrap_or_else(|| test_run_observation_summary(self.inner, row))
    }
}

fn test_run_sort_by_start(runs: &mut [TestRunSummary]) {
    runs.sort_by(|left, right| {
        right
            .started_at
            .cmp(&left.started_at)
            .then_with(|| left.run_id.cmp(&right.run_id))
    });
}

#[cfg(test)]
pub(crate) fn test_run_identity_summaries_locked(
    inner: &StateInner,
    run_id: &str,
) -> Vec<TestRunSummary> {
    TestRunIdentityIndex::new(inner).identity(run_id)
}

#[cfg(test)]
pub(crate) fn test_run_changed_row_summary_locked(
    inner: &StateInner,
    id: &str,
    row: &TestRunCommandObservation,
) -> TestRunSummary {
    TestRunIdentityIndex::new(inner).changed_row(id, row)
}

pub(crate) fn test_run_summaries_locked(inner: &StateInner) -> Vec<TestRunSummary> {
    let mut runs = test_run_full_summaries_locked(inner);
    let known: HashSet<_> = runs.iter().map(|run| run.run_id.clone()).collect();
    let indexed = test_run_indexed_ids(&inner.test_runs);
    runs.extend(
        inner
            .test_run_compacted
            .values()
            .filter(|row| {
                test_run_compact_is_installed_with(inner, row, |id| indexed.contains(id))
                    && !known.contains(&row.summary.run_id)
            })
            .map(|row| test_run_compacted_summary(inner, row))
            .filter(|run| run.registration.restart_would_void_evidence != Some(false)),
    );
    runs.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    runs
}
