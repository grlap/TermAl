// Observation-only facts for an ordinary or adopted runtime-started turn. Owns its
// stable identity, unbounded observed-check collection and immutable request
// preparation. Does not admit a turn, operate on grants or send a request.
// New module beside observation.rs.

use crate::engram::check::engram_check_command_outcome;
use crate::engram::check::engram_is_focused_node_check;
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_check_command, engram_check_command_like,
    engram_check_result_lines,
};
use crate::engram::declared_tests::EngramDeclaredBinding;
use crate::engram::host_adapter::{
    EngramAuthorityStoreKey, EngramBindingTarget, EngramConnectionConfig, EngramControlRequest,
    EngramControlWorkBinding, EngramExecutionOutcome, EngramExecutionSourceBasis, EngramHeldClaims,
    EngramTransportError, describe_engram_work_binding,
};
use crate::engram::named_root::{EngramNamedRootState, EngramRootCapture, EngramSourceRootState};
use crate::engram::source::{
    EngramInterTurnOccurrence, EngramMeasuredBaseline, EngramMeasuredSighting,
    EngramObservationInterval, EngramObservationPolicyBasis, EngramObservationRootBasis,
    EngramObservedSourceChange, EngramObservedTurnOutcome, EngramSourceObservationReceipt,
    EngramTurnSourceRoot, engram_work_source_root_for_claim,
};
use crate::engram::source::{
    engram_observation_same_source, engram_observation_source_formats_match,
};
use crate::engram::turn_checks::EngramVerificationKind;
use crate::engram::turn_checks::{EngramHost, EngramRecorderObservation};
use crate::engram::turn_checks::{EngramLaunchDisposition, engram_launch_disposition};
use crate::engram::unadmitted::delivery::{
    EngramRuntimeObservationDelivery, EngramRuntimeObservationReport,
};
use crate::engram::unadmitted::observation::{
    ENGRAM_OBSERVATION_MAX_CHECKS, EngramObservedCheck, EngramObservedCheckResult,
    EngramUnadmittedObservationBasis, engram_observation_instant, engram_observed_check_request,
    engram_source_sighting_request, engram_unadmitted_turn_request,
};
use crate::engram::unadmitted::worker::runtime_observation_retry_delay;
use crate::host_reads::source_capture::SourceBasisRefusal;
use crate::state::{AppState, SessionRecord, StateInner};
use anyhow::Result;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct EngramRuntimeObservedCommand {
    pub(crate) tool_key: String,
    pub(crate) simple: bool,
    // Keep the start's one-call and launcher interpretation through reload;
    // a completion label or exit alone cannot prove which command ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recognized_command: Option<EngramCheckCommand>,
    #[serde(default)]
    pub(crate) launch_only: bool,
    // A launcher invocation can end without proving that its background
    // test finished. Keep these two observed facts distinct.
    #[serde(default)]
    pub(crate) invocation_ended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) declared: Option<EngramDeclaredBinding>,
    pub(crate) check: EngramObservedCheck,
}

// Build and qualified launcher completions require their existing owner;
// a mismatched command or runner-looking stdout cannot supply the outcome.
pub(crate) fn runtime_observed_command_needs_completion(command: &EngramCheckCommand) -> bool {
    command.argv.is_empty()
        || command.kind == EngramVerificationKind::Build
        || engram_is_focused_node_check(command)
        || (command.program == "node" && command.literal_pipe)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct EngramRuntimeObservedTurn {
    pub(crate) host_turn_ref: String,
    pub(crate) adopted_at: String,
    pub(crate) notice_message_id: String,
    pub(crate) generation: u64,
    pub(crate) commands: Vec<EngramRuntimeObservedCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observed_outcome: Option<EngramObservedTurnOutcome>,
    #[serde(default)]
    pub(crate) source_attribution_uncertain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opening_root: Option<EngramRuntimeOpeningRoot>,
    #[serde(skip)]
    pub(crate) opening_prepared: bool,
    // Process-local opening image; closing jobs persist it in their existing scope.
    #[serde(skip)]
    pub(crate) opening_scope: Option<EngramRuntimeClosingScope>,
}

// Equality covers every retained observation fact, not process-local
// preparation progress that is deliberately absent from the stored image.
impl PartialEq for EngramRuntimeObservedTurn {
    fn eq(&self, other: &Self) -> bool {
        self.host_turn_ref == other.host_turn_ref
            && self.adopted_at == other.adopted_at
            && self.notice_message_id == other.notice_message_id
            && self.generation == other.generation
            && self.commands == other.commands
            && self.observed_outcome == other.observed_outcome
            && self.source_attribution_uncertain == other.source_attribution_uncertain
            && self.opening_root == other.opening_root
    }
}

impl Eq for EngramRuntimeObservedTurn {}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct EngramRuntimeOpeningRoot {
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) binding: EngramControlWorkBinding,
    pub(crate) provenance: EngramRootCapture,
    pub(crate) source_root: Option<EngramTurnSourceRoot>,
}

impl EngramRuntimeObservedTurn {
    pub(crate) fn adopted(notice_message_id: String, generation: u64) -> Self {
        Self::started(notice_message_id, generation)
    }

    // The existing anchor is an adoption notice for a runtime-started turn,
    // or the actual prompt message for an ordinary host-started turn.
    pub(crate) fn started(notice_message_id: String, generation: u64) -> Self {
        Self {
            host_turn_ref: format!("runtime-turn-{}", Uuid::new_v4()),
            adopted_at: unadmitted_observation_timestamp(),
            notice_message_id,
            generation,
            commands: Vec::new(),
            observed_outcome: None,
            source_attribution_uncertain: false,
            opening_root: None,
            opening_prepared: false,
            opening_scope: None,
        }
    }

    // This collection is independent of the local diagnostic ring. Neither
    // its number of commands nor the producer's inline-check limit truncates
    // it. Each command gets one immutable identity, including after reload.
    pub(crate) fn observe(&mut self, observation: &EngramRecorderObservation<'_>) {
        self.observe_with_facts(
            observation,
            None,
            None,
            None,
            matches!(
                observation,
                EngramRecorderObservation::CommandStarted { .. }
            ),
        );
    }

    pub(crate) fn observe_recognized(
        &mut self,
        observation: &EngramRecorderObservation<'_>,
        recognized: Option<&EngramCheckCommand>,
        declared: Option<&EngramDeclaredBinding>,
        fresh_start: bool,
    ) {
        self.observe_with_facts(observation, recognized, declared, None, fresh_start);
    }

    pub(crate) fn observe_with_facts(
        &mut self,
        observation: &EngramRecorderObservation<'_>,
        recognized: Option<&EngramCheckCommand>,
        declared: Option<&EngramDeclaredBinding>,
        artifact_outcome: Option<EngramExecutionOutcome>,
        fresh_start: bool,
    ) {
        let now = unadmitted_observation_timestamp();
        match observation {
            EngramRecorderObservation::CommandStarted { key, ran, .. }
            | EngramRecorderObservation::CommandDescribed { key, ran, .. } => {
                let Some(command) = recognized
                    .cloned()
                    .or_else(|| ran.and_then(engram_check_command))
                else {
                    return;
                };
                if let Some(previous) = self
                    .commands
                    .iter()
                    .rev()
                    .find(|entry| entry.tool_key == *key)
                {
                    // The existing recorder owns fresh starts. A repeated
                    // update cannot reopen a completed invocation or replace
                    // one that still awaits its terminal result.
                    if (!previous.invocation_ended && previous.check.finished_at.is_none())
                        || !fresh_start
                        || !matches!(
                            observation,
                            EngramRecorderObservation::CommandStarted { .. }
                        )
                    {
                        return;
                    }
                }
                let occurrence = self
                    .commands
                    .iter()
                    .filter(|entry| entry.tool_key == *key)
                    .count() as u64;
                self.commands.push(EngramRuntimeObservedCommand {
                    tool_key: (*key).to_owned(),
                    simple: command.simple,
                    recognized_command: Some(command.clone()),
                    // Reuse the launch owner's interpretation. A successful
                    // shell invocation can be only STARTED, not a test end.
                    launch_only: !matches!(
                        engram_launch_disposition(&command, EngramCommandExit::ReportedSuccess),
                        EngramLaunchDisposition::Ordinary
                    ),
                    invocation_ended: false,
                    declared: declared.cloned(),
                    check: EngramObservedCheck {
                        host_check_id: unadmitted_host_check_occurrence_id(
                            &self.host_turn_ref,
                            key,
                            occurrence,
                        ),
                        check_kind: command.kind,
                        observed_result: EngramObservedCheckResult::Indeterminate,
                        started_at: (fresh_start
                            && matches!(
                                observation,
                                EngramRecorderObservation::CommandStarted { .. }
                            ))
                        .then(|| now.clone()),
                        finished_at: None,
                        observed_at: now,
                        source_basis: None,
                        host_evidence_ref: None,
                    },
                });
            }
            EngramRecorderObservation::CommandFinished {
                key,
                command,
                reported_command,
                output,
                exit,
                runtime_output_cut,
                ..
            } => {
                if !self.commands.iter().any(|entry| entry.tool_key == *key) {
                    self.observe(&EngramRecorderObservation::CommandDescribed {
                        key,
                        ran: Some(command),
                        cwd: None,
                    });
                }
                let Some(entry) = self
                    .commands
                    .iter_mut()
                    .rev()
                    .find(|entry| entry.tool_key == *key)
                else {
                    return;
                };
                if entry.invocation_ended || entry.check.finished_at.is_some() {
                    return;
                }
                // An explicit later command must name the start's exact
                // interpretation. An absent actual command is distinct from
                // the provider's display title and keeps the original owner.
                let changed_command = entry.declared.is_none()
                    && reported_command.is_some_and(|ran| {
                        entry.recognized_command.as_ref().is_none_or(|started| {
                            engram_check_command_like(ran, started).as_ref() != Some(started)
                        })
                    });
                let outcome = if *runtime_output_cut || entry.launch_only || changed_command {
                    Some(EngramExecutionOutcome::Unknown)
                } else if entry.declared.is_some() {
                    if entry.declared.as_ref() == declared {
                        artifact_outcome.or(Some(EngramExecutionOutcome::Unknown))
                    } else {
                        Some(EngramExecutionOutcome::Unknown)
                    }
                } else if entry
                    .recognized_command
                    .as_ref()
                    .is_some_and(runtime_observed_command_needs_completion)
                {
                    artifact_outcome.or(Some(EngramExecutionOutcome::Unknown))
                } else {
                    entry.recognized_command.as_ref().and_then(|command| {
                        let lines = engram_check_result_lines(&command.program, output);
                        engram_check_command_outcome(
                            command,
                            exit.unwrap_or(EngramCommandExit::Unknown),
                            &lines,
                        )
                    })
                };
                entry.check.observed_result = match outcome {
                    Some(EngramExecutionOutcome::Succeeded) => EngramObservedCheckResult::Passed,
                    Some(EngramExecutionOutcome::Failed) => EngramObservedCheckResult::Failed,
                    Some(EngramExecutionOutcome::Unknown) | None => {
                        EngramObservedCheckResult::Indeterminate
                    }
                };
                // A background-launch result is not a terminal process result.
                if !matches!(exit, Some(EngramCommandExit::NotFinished)) {
                    entry.invocation_ended = true;
                    if !entry.launch_only {
                        entry.check.finished_at = Some(now.clone());
                    }
                }
                entry.check.observed_at = now;
            }
            EngramRecorderObservation::CommandAbandoned { key } => {
                // The recorder emits this for a proved denied/declined call,
                // not merely for a missing end. Launch classification does
                // not turn a proved denial into an observed invocation.
                if let Some(position) = self.commands.iter().rposition(|entry| {
                    entry.tool_key == *key
                        && !entry.invocation_ended
                        && entry.check.finished_at.is_none()
                }) {
                    self.commands.remove(position);
                }
            }
            EngramRecorderObservation::WorkspaceEdit { .. } => {}
        }
    }
}

pub(crate) fn unadmitted_observation_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn unadmitted_host_check_id(turn_ref: &str, tool_key: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((turn_ref.len() as u64).to_be_bytes());
    hash.update(turn_ref.as_bytes());
    hash.update(tool_key.as_bytes());
    // The 128-bit digest identifies the tool occurrence within this UUID
    // turn; both identities also fit together in a standalone request key.
    let digest = format!("{:x}", hash.finalize());
    format!("check-{}", &digest[..32])
}

fn unadmitted_host_check_occurrence_id(turn_ref: &str, tool_key: &str, occurrence: u64) -> String {
    let first = unadmitted_host_check_id(turn_ref, tool_key);
    if occurrence == 0 {
        return first;
    }
    let mut hash = Sha256::new();
    hash.update(b"termal-observed-check-occurrence-v1\0");
    hash.update(first.as_bytes());
    hash.update(occurrence.to_be_bytes());
    let digest = format!("{:x}", hash.finalize());
    format!("check-{}", &digest[..32])
}

// A measured checkpoint's exact binding accompanies its original endpoint.
// A missing or incompatible baseline remains unknown; it is never invented
// from the current source or re-timestamped to fit the producer window.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct EngramRuntimeCheckpointBasis {
    pub(crate) binding: EngramControlWorkBinding,
    pub(crate) endpoint: EngramMeasuredBaseline,
    /// The root image the endpoint was measured in: a named root's generation
    /// and state, or neither for an unnamed workdir. A later sighting compares
    /// only under the same image, so a rebind or renaming starts unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_root_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_root_state: Option<EngramSourceRootState>,
}

impl EngramRuntimeCheckpointBasis {
    pub(crate) fn of_sighting(
        binding: EngramControlWorkBinding,
        source_basis: &EngramExecutionSourceBasis,
        observed_at: &str,
    ) -> Self {
        Self {
            binding,
            endpoint: EngramMeasuredBaseline {
                source_id: source_basis.source_id.clone(),
                workspace_id: source_basis.workspace_id.clone(),
                source_revision: source_basis.source_revision.clone(),
                observed_at: observed_at.to_owned(),
            },
            source_root_generation: source_basis.source_root_generation,
            source_root_state: source_basis.source_root_state,
        }
    }
}

/// The baseline a settlement establishes, if any: the closing source sighting
/// of the session's newest turn, settled now from pending to a receipt that
/// Engram accounted as a sighting (an audit-only or other receipt is not), while
/// no later turn has started and the session still holds the sighting's exact
/// binding. A refused, failed or unresolved sighting establishes nothing.
pub(crate) fn engram_recorded_closing_baseline(
    record: &SessionRecord,
    expected: &EngramRuntimeObservationReport,
    next: &EngramRuntimeObservationReport,
    envelope_index: usize,
) -> Option<EngramRuntimeCheckpointBasis> {
    let before = expected.envelopes.get(envelope_index)?;
    let after = next.envelopes.get(envelope_index)?;
    let EngramRuntimeObservationDelivery::Recorded { receipt } = &after.delivery else {
        return None;
    };
    if !matches!(
        before.delivery,
        EngramRuntimeObservationDelivery::Pending { .. }
    ) {
        return None;
    }
    let Ok(EngramControlRequest::ExecutionObserve { observation, .. }) =
        serde_json::from_value::<EngramControlRequest>(after.request.clone())
    else {
        return None;
    };
    let EngramInterTurnOccurrence::SourceSighting {
        source_basis,
        observed_at,
    } = &observation.occurrence
    else {
        return None;
    };
    let accepted = EngramSourceObservationReceipt::from_recorded_result(
        receipt.clone(),
        &observation,
        &next.observing_session,
    )
    .is_ok_and(|receipt| receipt.is_sighting());
    // Only the exact turn this process closed last qualifies, identified by
    // its unique turn reference, never by a generation number (those restart
    // with the host): a report from before a restart never does. Any later
    // close replaces that reference, and any later turn start moves the
    // active generation past the report's.
    let newest = record.engram.runtime_closed_turn_ref.as_deref()
        == Some(next.host_turn_ref.as_str())
        && record.active_turn_generation == next.generation;
    let bound = record.engram.work_binding.as_ref() == Some(&observation.binding);
    (accepted && newest && bound).then(|| {
        EngramRuntimeCheckpointBasis::of_sighting(
            observation.binding.clone(),
            source_basis,
            observed_at,
        )
    })
}

// Closing facts wait durably for off-thread measurement/preparation. The
// original checkpoint is captured before a successor turn can replace it.
// When `last_error` equals `terminal_failure`, the wire form omits `last_error`
// so the identical text is persisted once; deserialization restores both fields
// while keeping distinct values and explicit null `last_error` intact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramRuntimeClosingJob {
    pub(crate) trace: EngramRuntimeObservedTurn,
    pub(crate) baseline: Option<EngramRuntimeCheckpointBasis>,
    // Frozen before trace removal; old jobs conservatively have no fallback.
    pub(crate) registered_check_baselines: Vec<EngramRuntimeCheckpointBasis>,
    pub(crate) scope: EngramRuntimeClosingScope,
    pub(crate) policy: Option<EngramObservationPolicyBasis>,
    pub(crate) attempts: u32,
    pub(crate) retry_at: String,
    pub(crate) last_error: Option<String>,
    pub(crate) terminal_failure: Option<String>,
    pub(crate) scope_mismatch: Option<RuntimeScopeMismatch>,
}

fn deserialize_present_optional_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Serialize)]
struct EngramRuntimeClosingJobSerialize<'a> {
    trace: &'a EngramRuntimeObservedTurn,
    baseline: &'a Option<EngramRuntimeCheckpointBasis>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    registered_check_baselines: &'a Vec<EngramRuntimeCheckpointBasis>,
    scope: &'a EngramRuntimeClosingScope,
    policy: &'a Option<EngramObservationPolicyBasis>,
    attempts: u32,
    retry_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<&'a Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_failure: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_mismatch: &'a Option<RuntimeScopeMismatch>,
}

#[derive(Deserialize)]
struct EngramRuntimeClosingJobDeserialize {
    trace: EngramRuntimeObservedTurn,
    baseline: Option<EngramRuntimeCheckpointBasis>,
    #[serde(default)]
    registered_check_baselines: Vec<EngramRuntimeCheckpointBasis>,
    scope: EngramRuntimeClosingScope,
    policy: Option<EngramObservationPolicyBasis>,
    attempts: u32,
    retry_at: String,
    #[serde(default, deserialize_with = "deserialize_present_optional_string")]
    last_error: Option<Option<String>>,
    #[serde(default)]
    terminal_failure: Option<String>,
    #[serde(default)]
    scope_mismatch: Option<RuntimeScopeMismatch>,
}

impl Serialize for EngramRuntimeClosingJob {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let omit_duplicate_last_error =
            self.terminal_failure.is_some() && self.last_error == self.terminal_failure;
        EngramRuntimeClosingJobSerialize {
            trace: &self.trace,
            baseline: &self.baseline,
            registered_check_baselines: &self.registered_check_baselines,
            scope: &self.scope,
            policy: &self.policy,
            attempts: self.attempts,
            retry_at: &self.retry_at,
            last_error: (!omit_duplicate_last_error).then_some(&self.last_error),
            terminal_failure: &self.terminal_failure,
            scope_mismatch: &self.scope_mismatch,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EngramRuntimeClosingJob {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = EngramRuntimeClosingJobDeserialize::deserialize(deserializer)?;
        let last_error = match raw.last_error {
            Some(value) => value,
            None => raw.terminal_failure.clone(),
        };
        Ok(Self {
            trace: raw.trace,
            baseline: raw.baseline,
            registered_check_baselines: raw.registered_check_baselines,
            scope: raw.scope,
            policy: raw.policy,
            attempts: raw.attempts,
            retry_at: raw.retry_at,
            last_error,
            terminal_failure: raw.terminal_failure,
            scope_mismatch: raw.scope_mismatch,
        })
    }
}

impl EngramRuntimeClosingJob {
    pub(crate) fn new(
        trace: EngramRuntimeObservedTurn,
        baseline: Option<EngramRuntimeCheckpointBasis>,
        scope: EngramRuntimeClosingScope,
    ) -> Self {
        Self {
            trace,
            baseline,
            registered_check_baselines: Vec::new(),
            scope,
            policy: None,
            attempts: 0,
            retry_at: unadmitted_observation_timestamp(),
            last_error: None,
            terminal_failure: None,
            scope_mismatch: None,
        }
    }

    pub(crate) fn failed(&self, session_id: &str, error: &EngramTransportError) -> Self {
        let mut next = self.clone();
        // Preparation still depends on the current source and binding. Only
        // an already prepared, immutable report can wait for the store.
        next.attempts = next.attempts.saturating_add(1);
        next.retry_at = (chrono::Utc::now()
            + runtime_observation_retry_delay(session_id, next.attempts))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        next.last_error = Some(error.message.clone());
        next.scope_mismatch = error.observation_scope_mismatch;
        next
    }
}

// Immutable work association captured under the terminal transition lock.
// The reporting policy is pinned separately, off-thread, before measurement.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct EngramRuntimeClosingScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) binding: Option<EngramControlWorkBinding>,
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) connection: EngramConnectionConfig,
    // Preserve older closing images as data without treating their fields as
    // work-session credentials or current association requirements.
    #[serde(default, flatten)]
    pub(crate) historical_fields: BTreeMap<String, Value>,
    pub(crate) root: EngramNamedRootState,
    pub(crate) workdir: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "generation", rename_all = "snake_case")]
pub(crate) enum ObservationRootSummary {
    Unnamed,
    Bound(i64),
    Released(i64),
    Unknown,
}

impl From<&EngramNamedRootState> for ObservationRootSummary {
    fn from(root: &EngramNamedRootState) -> Self {
        match root {
            EngramNamedRootState::Bound { generation, .. } => Self::Bound(*generation),
            EngramNamedRootState::UnboundByRelease {
                last_generation, ..
            } => Self::Released(*last_generation),
            EngramNamedRootState::None => Self::Unnamed,
            EngramNamedRootState::Unknown => Self::Unknown,
        }
    }
}

impl std::fmt::Display for ObservationRootSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bound(generation) => write!(f, "bound at generation {generation}"),
            Self::Released(generation) => write!(f, "released at generation {generation}"),
            Self::Unnamed => f.write_str("unnamed"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// Public refusal details. Only host-defined categories and numeric facts can be retained here.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "category", rename_all = "snake_case")]
pub(crate) enum RuntimeScopeMismatch {
    Work,
    ClaimFence {
        pinned: i64,
        current: i64,
    },
    Claim,
    WorkRevision {
        pinned: i64,
        current: i64,
    },
    Root {
        pinned: ObservationRootSummary,
        current: ObservationRootSummary,
    },
    Workdir,
    Store,
    Connection,
    PredecessorCustody,
    ScopeUnavailable,
}

impl RuntimeScopeMismatch {
    pub(super) fn held_claim(
        pinned: &EngramControlWorkBinding,
        held: &EngramHeldClaims,
    ) -> Option<Self> {
        // Only a complete binding for the opening claim can explain its refusal.
        let claim = held
            .items
            .iter()
            .find(|claim| claim.work_id == pinned.work_id && claim.claim_id == pinned.claim_id)?;
        let current = claim.control_binding.as_ref()?;
        (current != pinned
            && current.work_id == claim.work_id
            && current.claim_id == claim.claim_id
            && current.claim_fence == claim.claim_fence)
            .then(|| Self::binding(pinned, current))
    }

    pub(crate) fn binding(
        pinned: &EngramControlWorkBinding,
        current: &EngramControlWorkBinding,
    ) -> Self {
        if pinned.work_id != current.work_id {
            Self::Work
        } else if pinned.claim_fence != current.claim_fence {
            Self::ClaimFence {
                pinned: pinned.claim_fence,
                current: current.claim_fence,
            }
        } else if pinned.claim_id != current.claim_id
            || pinned.run_id != current.run_id
            || pinned.root_execution_id != current.root_execution_id
        {
            Self::Claim
        } else {
            Self::WorkRevision {
                pinned: pinned.work_revision,
                current: current.work_revision,
            }
        }
    }

    pub(crate) fn root(pinned: &EngramNamedRootState, current: &EngramNamedRootState) -> Self {
        Self::Root {
            pinned: pinned.into(),
            current: current.into(),
        }
    }
}

impl std::fmt::Display for RuntimeScopeMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Work => f.write_str("work item changed"),
            Self::ClaimFence { pinned, current } => {
                write!(f, "claim fence changed from {pinned} to {current}")
            }
            Self::Claim => f.write_str("claim or execution changed"),
            Self::WorkRevision { pinned, current } => {
                write!(f, "work revision changed from {pinned} to {current}")
            }
            Self::Root { pinned, current } if pinned == current => {
                write!(
                    f,
                    "named root details changed within the same state ({pinned})"
                )
            }
            Self::Root { pinned, current } => {
                write!(f, "named root changed (pinned {pinned}, current {current})")
            }
            Self::Workdir => f.write_str("working directory changed"),
            Self::Store => f.write_str("authority store changed"),
            Self::Connection => f.write_str("connection authority changed"),
            Self::PredecessorCustody => f.write_str("predecessor report custody changed"),
            Self::ScopeUnavailable => f.write_str("current scope unavailable"),
        }
    }
}

impl EngramRuntimeClosingScope {
    pub(crate) fn mismatch(&self, current: &Self) -> Option<RuntimeScopeMismatch> {
        if self.store != current.store {
            Some(RuntimeScopeMismatch::Store)
        } else if !self
            .connection
            .same_observation_authority(&current.connection)
        {
            Some(RuntimeScopeMismatch::Connection)
        } else if self.binding != current.binding {
            Some(match (&self.binding, &current.binding) {
                (Some(old), Some(new)) => RuntimeScopeMismatch::binding(old, new),
                _ => RuntimeScopeMismatch::Claim,
            })
        } else if self.root != current.root {
            Some(RuntimeScopeMismatch::root(&self.root, &current.root))
        } else if self.workdir != current.workdir {
            Some(RuntimeScopeMismatch::Workdir)
        } else {
            None
        }
    }

    pub(crate) fn capture(inner: &StateInner, session_id: &str) -> Result<Self, String> {
        Self::capture_with_binding(inner, session_id, None)
    }

    pub(crate) fn capture_with_binding(
        inner: &StateInner,
        session_id: &str,
        binding: Option<&EngramControlWorkBinding>,
    ) -> Result<Self, String> {
        let target = AppState::engram_source_root_target_locked(inner, session_id)?
            .ok_or_else(|| "no configured Engram connection".to_owned())?;
        let binding = binding.cloned().or(target.work_binding);
        let store = target
            .settings
            .authority_store_key
            .ok_or_else(|| "no verified store".to_owned())?;
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| "session disappeared".to_owned())?;
        let record = &inner.sessions[index];
        let root = if let Some(entry) = binding.as_ref().and_then(|binding| {
            engram_work_source_root_for_claim(
                &inner.engram_work_source_roots,
                &store,
                &binding.work_id,
                &binding.claim_id,
            )
        }) {
            EngramNamedRootState::Bound {
                workspace_id: entry.root.clone(),
                generation: i64::try_from(entry.generation)
                    .map_err(|_| "named root generation is out of range".to_owned())?,
                named_at: entry.named_at.clone(),
            }
        } else {
            record
                .engram
                .named_root
                .clone()
                .unwrap_or(EngramNamedRootState::None)
        };
        Ok(Self {
            binding,
            store,
            connection: target.connection,
            historical_fields: BTreeMap::new(),
            root,
            workdir: record.session.workdir.clone(),
        })
    }

    pub(crate) fn label(&self) -> String {
        format!(
            "binding={} root={:?} workdir={}",
            describe_engram_work_binding(self.binding.as_ref()),
            self.root,
            self.workdir
        )
    }

    pub(crate) fn require_current(
        &self,
        inner: &StateInner,
        session_id: &str,
    ) -> Result<(), EngramTransportError> {
        let restored_binding = inner
            .find_session_index(session_id)
            .filter(|&index| inner.sessions[index].engram.work_binding.is_none())
            .and(self.binding.as_ref());
        let current =
            Self::capture_with_binding(inner, session_id, restored_binding).map(|mut current| {
                if self.binding.is_none() {
                    // No claim has been attributed yet. Only connection, store
                    // and workdir are pinned until the worker retains a canonical
                    // work association and its local root image.
                    current.binding = None;
                    current.root = self.root.clone();
                }
                current
            });
        let mismatch = match &current {
            Ok(current) => match self.mismatch(current) {
                Some(mismatch) => mismatch,
                None => return Ok(()),
            },
            Err(_) => RuntimeScopeMismatch::ScopeUnavailable,
        };
        let current = current
            .map(|scope| scope.label())
            .unwrap_or_else(|reason| reason);
        let mut error = EngramTransportError::local_state(format!(
            "not reported: scope changed; pinned [{}], current [{}] (binding, root, store or connection differs)",
            self.label(),
            current
        ));
        error.observation_scope_mismatch = Some(mismatch);
        error.code = Some("runtime_observation_scope_changed".to_owned());
        Err(error)
    }
}

pub(crate) enum EngramRuntimeClosingOutcome {
    BindingRecoveryPending,
    Unclaimed,
    Binding(EngramRuntimeClosingScope),
    Policy(EngramObservationPolicyBasis),
    FocusChanged {
        binding: EngramControlWorkBinding,
        mismatch: RuntimeScopeMismatch,
        refreshed: bool,
        /// The held claims read of this pass still lists the claim the
        /// closed turn opened with: the refusal may name the write that
        /// returns to it, on the condition that the claim is still held.
        left_held: bool,
    },
    Report(EngramRuntimeObservationReport, Option<SourceBasisRefusal>),
    // Process-local prospective work, never part of the persisted report.
    // Install the old report before publishing the successor association.
    ReportWithFocus {
        report: EngramRuntimeObservationReport,
        source_refusal: Option<SourceBasisRefusal>,
        target: Box<EngramBindingTarget>,
        binding: EngramControlWorkBinding,
        deadline: std::time::Instant,
    },
    // The focus moved to another held item, and the report this turn keeps
    // under its own item could not be prepared. Process-local as above: the
    // failure is installed first, and the focus is published only once the
    // job has no further attempt that needs its original association.
    FailedWithFocus {
        error: EngramTransportError,
        target: Box<EngramBindingTarget>,
        binding: EngramControlWorkBinding,
        deadline: std::time::Instant,
    },
}

// An unmeasured closing cut still bounds the observed outcome/check facts.
// It is never a source sighting, a revision or an assumed source change.
#[derive(Clone, Debug)]
pub(crate) enum EngramRuntimeClosingSource {
    Measured(EngramMeasuredSighting),
    #[cfg(test)]
    UnsupportedGitlinks {
        observed_at: String,
    },
    Unavailable {
        observed_at: String,
    },
}

impl EngramRuntimeClosingSource {
    pub(crate) fn sighting(&self) -> Option<&EngramMeasuredSighting> {
        match self {
            Self::Measured(sighting) => Some(sighting),
            #[cfg(test)]
            Self::UnsupportedGitlinks { .. } => None,
            Self::Unavailable { .. } => None,
        }
    }

    pub(crate) fn observed_at(&self) -> &str {
        match self {
            Self::Measured(sighting) => &sighting.observed_at,
            #[cfg(test)]
            Self::UnsupportedGitlinks { observed_at } => observed_at,
            Self::Unavailable { observed_at } => observed_at,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EngramRuntimeClosingCapture {
    pub(crate) binding: EngramControlWorkBinding,
    pub(crate) root_basis: EngramObservationRootBasis,
    pub(crate) source: EngramRuntimeClosingSource,
    pub(crate) baseline: Option<EngramRuntimeCheckpointBasis>,
    pub(crate) registered_check_baselines: Vec<EngramRuntimeCheckpointBasis>,
    pub(crate) policy: EngramObservationPolicyBasis,
}

impl EngramRuntimeClosingCapture {
    pub(crate) fn source_change(&self) -> Option<EngramObservedSourceChange> {
        let sighting = self.source.sighting()?;
        let source = &sighting.source_basis;
        let same_scope = |basis: &EngramRuntimeCheckpointBasis| {
            basis.binding == self.binding
                && basis.endpoint.workspace_id == source.workspace_id
                && basis.source_root_generation == source.source_root_generation
                && basis.source_root_state == source.source_root_state
        };
        let mixed = |basis: &EngramRuntimeCheckpointBasis| {
            same_scope(basis)
                && basis
                    .endpoint
                    .source_id
                    .as_ref()
                    .zip(source.source_id.as_ref())
                    .is_some_and(|(before, after)| !before.same_format(after))
        };
        let comparable = |basis: &EngramRuntimeCheckpointBasis| {
            same_scope(basis)
                && engram_observation_source_formats_match(
                    basis.endpoint.source_id.as_ref(),
                    source.source_id.as_ref(),
                )
        };
        let compatible = self.baseline.as_ref().filter(|basis| comparable(basis));
        let closed_at = EngramHost::check_timestamp(&sighting.observed_at);
        let mut checked = self
            .registered_check_baselines
            .iter()
            .filter(|basis| {
                comparable(basis)
                    && EngramHost::check_timestamp(&basis.endpoint.observed_at)
                        .zip(closed_at)
                        .is_some_and(|(before, after)| before <= after)
            })
            .peekable();
        let has_comparable_check = checked.peek().is_some();
        // Every qualifying check participates, even when the previous
        // checkpoint or the last check equals the close (X -> Y -> X).
        if let Some(basis) =
            checked.find(|basis| !engram_observation_same_source(&basis.endpoint, source))
        {
            return Some(EngramObservedSourceChange::ContentComparison {
                workspace_id: source.workspace_id.clone(),
                baseline: basis.endpoint.clone(),
                sighting: sighting.clone(),
            });
        }
        match compatible {
            Some(basis) if engram_observation_same_source(&basis.endpoint, source) => None,
            Some(basis) => Some(EngramObservedSourceChange::ContentComparison {
                workspace_id: source.workspace_id.clone(),
                baseline: basis.endpoint.clone(),
                sighting: sighting.clone(),
            }),
            None if has_comparable_check => None,
            // A known on-scope baseline in a different wire format is not missing.
            None if self
                .baseline
                .iter()
                .chain(&self.registered_check_baselines)
                .any(mixed) =>
            {
                None
            }
            None => Some(EngramObservedSourceChange::AssumedMissingBaseline {
                workspace_id: source.workspace_id.clone(),
                sighting: sighting.clone(),
            }),
        }
    }
}

// Request construction is separate from delivery. Once persisted, each
// serialized request is replayed exactly; a later policy, root, binding or
// source read never rewrites an uncertain earlier request.
pub(crate) fn prepare_runtime_observations(
    trace: &EngramRuntimeObservedTurn,
    capture: EngramRuntimeClosingCapture,
    built_at: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<Value>, EngramTransportError> {
    let source_change = (!trace.source_attribution_uncertain)
        .then(|| capture.source_change())
        .flatten();
    let adoption = engram_observation_instant(&trace.adopted_at, "actual adoption")
        .map_err(EngramTransportError::protocol)?;
    let mut from = adoption;
    if let Some(EngramObservedSourceChange::ContentComparison { baseline, .. }) = &source_change {
        let earlier =
            engram_observation_instant(&baseline.observed_at, "original checkpoint baseline")
                .map_err(EngramTransportError::protocol)?;
        from = from.min(earlier);
    }
    let through = engram_observation_instant(capture.source.observed_at(), "closing observation")
        .map_err(EngramTransportError::protocol)?;
    if through < adoption || through > built_at {
        return Err(EngramTransportError::protocol(
            "runtime observation has an invalid closing cut",
        ));
    }
    let basis = |key: String| EngramUnadmittedObservationBasis {
        idempotency_key: key,
        binding: capture.binding.clone(),
        root_basis: capture.root_basis.clone(),
        observed_interval: EngramObservationInterval {
            from: from.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            through: through.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        },
        policy_basis: capture.policy.clone(),
    };
    let checks = trace
        .commands
        .iter()
        .map(|entry| entry.check.clone())
        .collect::<Vec<_>>();
    let inline = checks.len().min(ENGRAM_OBSERVATION_MAX_CHECKS);
    let mut first = engram_unadmitted_turn_request(
        basis(format!("termal-unadmitted:{}", trace.host_turn_ref)),
        trace.host_turn_ref.clone(),
        source_change,
        checks[..inline].to_vec(),
        built_at,
    )?;
    if let EngramControlRequest::ExecutionObserve { observation, .. } = &mut first
        && let EngramInterTurnOccurrence::UnadmittedTurn {
            observed_outcome, ..
        } = &mut observation.occurrence
    {
        *observed_outcome = trace.observed_outcome;
    }
    let mut requests = vec![serde_json::to_value(first).map_err(|error| {
        EngramTransportError::protocol(format!("could not serialize runtime observation: {error}"))
    })?];
    for check in &checks[inline..] {
        let key = format!(
            "termal-observed:{}:{}",
            trace.host_turn_ref, check.host_check_id
        );
        let request = engram_observed_check_request(
            basis(key),
            trace.host_turn_ref.clone(),
            check.clone(),
            built_at,
        )?;
        requests.push(serde_json::to_value(request).map_err(|error| {
            EngramTransportError::protocol(format!("could not serialize observed check: {error}"))
        })?);
    }
    if !trace.source_attribution_uncertain
        && let Some(sighting) = capture.source.sighting()
    {
        let request = engram_source_sighting_request(
            basis(format!("termal-source-sighting:{}", trace.host_turn_ref)),
            sighting.clone(),
            built_at,
        )?;
        requests.push(serde_json::to_value(request).map_err(|error| {
            EngramTransportError::protocol(format!(
                "could not serialize measured source sighting: {error}"
            ))
        })?);
    }
    Ok(requests)
}
