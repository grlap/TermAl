// Shared canonical membership extractors, typed query encoders, and active-row
// classification for the five cold-history fields. Both in-memory RowIndex
// structures and the disk-only SQLite derived index share the exact same
// membership definitions.

use crate::engram::host_adapter::EngramAuthorityStoreKey;
use crate::engram::named_root::{
    ENGRAM_NAMING_HISTORY_EPOCH, EngramAuthorityPhase, EngramWorkNamingHistory,
};
use crate::engram::source::EngramSourceSightingOwner;
use crate::engram::verification_record::{
    TestRunVerificationAck, engram_verification_record_tick_eligible,
};
use crate::test_run::{
    TestRunCausalKey, TestRunCheckBucket, TestRunCommandObservation, TestRunCompacted,
    TestRunCompactedMembership, TestRunLifecycleKey, TestRunObservationMembership,
    TestRunRegistration, TestRunRegistrationMembership, TestRunRuntimeToolBucket,
    for_each_compacted_index_membership, for_each_observation_index_membership,
    for_each_registration_index_membership, observation_is_monitored, observation_is_terminal,
    registration_has_pending_plain_writer, registration_needs_native_terminal_retention,
};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Component, Path, Prefix};

/// The five metadata-unit fields eligible for cold-history indexing and
/// bounded resident retention.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ColdHistoryField {
    TestRunRegistrations,
    TestRunObservations,
    TestRunCompacted,
    EngramWorkNamingHistory,
    EngramSourceSightings,
}

pub(crate) const COLD_HISTORY_FIELDS: [ColdHistoryField; 5] = [
    ColdHistoryField::TestRunRegistrations,
    ColdHistoryField::TestRunObservations,
    ColdHistoryField::TestRunCompacted,
    ColdHistoryField::EngramWorkNamingHistory,
    ColdHistoryField::EngramSourceSightings,
];

impl ColdHistoryField {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::TestRunRegistrations => "testRunRegistrations",
            Self::TestRunObservations => "testRunObservations",
            Self::TestRunCompacted => "testRunCompacted",
            Self::EngramWorkNamingHistory => "engramWorkNamingHistory",
            Self::EngramSourceSightings => "engramSourceSightings",
        }
    }

    pub(crate) fn from_str(field_name: &str) -> Option<Self> {
        match field_name {
            "testRunRegistrations" => Some(Self::TestRunRegistrations),
            "testRunObservations" => Some(Self::TestRunObservations),
            "testRunCompacted" => Some(Self::TestRunCompacted),
            "engramWorkNamingHistory" => Some(Self::EngramWorkNamingHistory),
            "engramSourceSightings" => Some(Self::EngramSourceSightings),
            _ => None,
        }
    }

    pub(crate) const fn is_map(self) -> bool {
        matches!(
            self,
            Self::TestRunRegistrations | Self::TestRunObservations | Self::TestRunCompacted
        )
    }

    #[allow(dead_code)]
    pub(crate) const fn is_vec(self) -> bool {
        !self.is_map()
    }

    #[allow(dead_code)]
    pub(crate) const fn header_kind(self) -> &'static str {
        if self.is_map() { "object" } else { "array" }
    }

    #[allow(dead_code)]
    pub(crate) fn physical_key_for_map_key(logical_key: &str) -> String {
        format!("/{logical_key}")
    }

    #[allow(dead_code)]
    pub(crate) fn physical_key_for_ordinal(ordinal: usize) -> String {
        format!("/{ordinal:020}")
    }

    #[allow(dead_code)]
    pub(crate) fn logical_key_from_physical(item_key: &str) -> Option<&str> {
        item_key.strip_prefix('/')
    }

    #[allow(dead_code)]
    pub(crate) fn ordinal_from_physical(item_key: &str) -> Option<usize> {
        item_key
            .strip_prefix('/')
            .filter(|digits| digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<usize>().ok())
    }
}

/// Derived index family stored in `state_cold_history_index.family`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ColdHistoryIndexFamily {
    RegRun,
    RegCausal,
    RegCausalExecution,
    RegPlainWriter,
    RegActive,
    ObsLifecycle,
    ObsProducer,
    ObsCheck,
    ObsRuntimeTool,
    ObsSummaryRun,
    ObsArtifactRun,
    ObsTerminalByProject,
    ObsTerminalArtifactRun,
    ObsUnfinishedArtifactRun,
    ObsActive,
    CmpCausal,
    CmpCausalExecution,
    CmpLifecycle,
    CmpSummaryRun,
    CmpArtifactRun,
    CmpReferencedRun,
    CmpRuntimeTool,
    CmpExecution,
    CmpActive,
    NamingWork,
    NamingBoundRun,
    NamingActive,
    SightingTag,
}

impl ColdHistoryIndexFamily {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::RegRun => "reg_run",
            Self::RegCausal => "reg_causal",
            Self::RegCausalExecution => "reg_causal_execution",
            Self::RegPlainWriter => "reg_plain_writer",
            Self::RegActive => "reg_active",
            Self::ObsLifecycle => "obs_lifecycle",
            Self::ObsProducer => "obs_producer",
            Self::ObsCheck => "obs_check",
            Self::ObsRuntimeTool => "obs_runtime_tool",
            Self::ObsSummaryRun => "obs_summary_run",
            Self::ObsArtifactRun => "obs_artifact_run",
            Self::ObsTerminalByProject => "obs_terminal_by_project",
            Self::ObsTerminalArtifactRun => "obs_terminal_artifact_run",
            Self::ObsUnfinishedArtifactRun => "obs_unfinished_artifact_run",
            Self::ObsActive => "obs_active",
            Self::CmpCausal => "cmp_causal",
            Self::CmpCausalExecution => "cmp_causal_execution",
            Self::CmpLifecycle => "cmp_lifecycle",
            Self::CmpSummaryRun => "cmp_summary_run",
            Self::CmpArtifactRun => "cmp_artifact_run",
            Self::CmpReferencedRun => "cmp_referenced_run",
            Self::CmpRuntimeTool => "cmp_runtime_tool",
            Self::CmpExecution => "cmp_execution",
            Self::CmpActive => "cmp_active",
            Self::NamingWork => "naming_work",
            Self::NamingBoundRun => "naming_bound_run",
            Self::NamingActive => "naming_active",
            Self::SightingTag => "sighting_tag",
        }
    }

    pub(crate) fn from_str(name: &str) -> Option<Self> {
        match name {
            "reg_run" => Some(Self::RegRun),
            "reg_causal" => Some(Self::RegCausal),
            "reg_causal_execution" => Some(Self::RegCausalExecution),
            "reg_plain_writer" => Some(Self::RegPlainWriter),
            "reg_active" => Some(Self::RegActive),
            "obs_lifecycle" => Some(Self::ObsLifecycle),
            "obs_producer" => Some(Self::ObsProducer),
            "obs_check" => Some(Self::ObsCheck),
            "obs_runtime_tool" => Some(Self::ObsRuntimeTool),
            "obs_summary_run" => Some(Self::ObsSummaryRun),
            "obs_artifact_run" => Some(Self::ObsArtifactRun),
            "obs_terminal_by_project" => Some(Self::ObsTerminalByProject),
            "obs_terminal_artifact_run" => Some(Self::ObsTerminalArtifactRun),
            "obs_unfinished_artifact_run" => Some(Self::ObsUnfinishedArtifactRun),
            "obs_active" => Some(Self::ObsActive),
            "cmp_causal" => Some(Self::CmpCausal),
            "cmp_causal_execution" => Some(Self::CmpCausalExecution),
            "cmp_lifecycle" => Some(Self::CmpLifecycle),
            "cmp_summary_run" => Some(Self::CmpSummaryRun),
            "cmp_artifact_run" => Some(Self::CmpArtifactRun),
            "cmp_referenced_run" => Some(Self::CmpReferencedRun),
            "cmp_runtime_tool" => Some(Self::CmpRuntimeTool),
            "cmp_execution" => Some(Self::CmpExecution),
            "cmp_active" => Some(Self::CmpActive),
            "naming_work" => Some(Self::NamingWork),
            "naming_bound_run" => Some(Self::NamingBoundRun),
            "naming_active" => Some(Self::NamingActive),
            "sighting_tag" => Some(Self::SightingTag),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub(crate) const fn field(self) -> ColdHistoryField {
        match self {
            Self::RegRun
            | Self::RegCausal
            | Self::RegCausalExecution
            | Self::RegPlainWriter
            | Self::RegActive => ColdHistoryField::TestRunRegistrations,
            Self::ObsLifecycle
            | Self::ObsProducer
            | Self::ObsCheck
            | Self::ObsRuntimeTool
            | Self::ObsSummaryRun
            | Self::ObsArtifactRun
            | Self::ObsTerminalByProject
            | Self::ObsTerminalArtifactRun
            | Self::ObsUnfinishedArtifactRun
            | Self::ObsActive => ColdHistoryField::TestRunObservations,
            Self::CmpCausal
            | Self::CmpCausalExecution
            | Self::CmpLifecycle
            | Self::CmpSummaryRun
            | Self::CmpArtifactRun
            | Self::CmpReferencedRun
            | Self::CmpRuntimeTool
            | Self::CmpExecution
            | Self::CmpActive => ColdHistoryField::TestRunCompacted,
            Self::NamingWork | Self::NamingBoundRun | Self::NamingActive => {
                ColdHistoryField::EngramWorkNamingHistory
            }
            Self::SightingTag => ColdHistoryField::EngramSourceSightings,
        }
    }
}

/// One canonical derived membership tuple `(family, tuple_key)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ColdHistoryMembership {
    pub(crate) family: ColdHistoryIndexFamily,
    pub(crate) tuple_key: String,
}

impl ColdHistoryMembership {
    pub(crate) fn new(family: ColdHistoryIndexFamily, tuple_key: String) -> Self {
        Self { family, tuple_key }
    }

    #[allow(dead_code)]
    pub(crate) fn estimated_bytes(&self) -> usize {
        self.family.as_str().len() + self.tuple_key.len()
    }
}

fn encode_str_tuple(value: &str) -> Result<String> {
    serde_json::to_string(&value).context("failed to encode string index tuple")
}

fn encode_opt_str_tuple(value: Option<&str>) -> Result<String> {
    serde_json::to_string(&value).context("failed to encode optional string index tuple")
}

fn encode_causal_tuple(key: &TestRunCausalKey) -> Result<String> {
    serde_json::to_string(&(&key.0, &key.1, &key.2)).context("failed to encode causal index tuple")
}

/// Canonical prefix representation matching `std::path::PrefixComponent::eq`
/// (which compares the parsed `Prefix` kind and its fields rather than raw
/// spelling), without case-folding non-drive segments or lossy UTF-8 decoding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) enum EncodedPathPrefix {
    Verbatim(Vec<u8>),
    VerbatimUnc(Vec<u8>, Vec<u8>),
    VerbatimDisk(u8),
    DeviceNs(Vec<u8>),
    Unc(Vec<u8>, Vec<u8>),
    Disk(u8),
}

/// Canonical path-component representation bijective with `std::path::Path::eq`
/// (`self.components() == other.components()`): preserves exact component
/// variants, boundaries, and raw encoded byte lengths with zero filesystem I/O,
/// zero `..` resolution, and zero platform-inappropriate separator rewriting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) enum EncodedPathComponent {
    Prefix(EncodedPathPrefix),
    RootDir,
    CurDir,
    ParentDir,
    Normal(Vec<u8>),
}

pub(crate) fn encode_path_prefix_kind(prefix: Prefix<'_>) -> EncodedPathPrefix {
    match prefix {
        Prefix::Verbatim(part) => EncodedPathPrefix::Verbatim(part.as_encoded_bytes().to_vec()),
        Prefix::VerbatimUNC(server, share) => EncodedPathPrefix::VerbatimUnc(
            server.as_encoded_bytes().to_vec(),
            share.as_encoded_bytes().to_vec(),
        ),
        Prefix::VerbatimDisk(drive) => EncodedPathPrefix::VerbatimDisk(drive),
        Prefix::DeviceNS(device) => EncodedPathPrefix::DeviceNs(device.as_encoded_bytes().to_vec()),
        Prefix::UNC(server, share) => EncodedPathPrefix::Unc(
            server.as_encoded_bytes().to_vec(),
            share.as_encoded_bytes().to_vec(),
        ),
        Prefix::Disk(drive) => EncodedPathPrefix::Disk(drive),
    }
}

pub(crate) fn encode_path_components_key(path: &Path) -> Vec<EncodedPathComponent> {
    path.components()
        .map(|component| match component {
            Component::Prefix(prefix) => {
                EncodedPathComponent::Prefix(encode_path_prefix_kind(prefix.kind()))
            }
            Component::RootDir => EncodedPathComponent::RootDir,
            Component::CurDir => EncodedPathComponent::CurDir,
            Component::ParentDir => EncodedPathComponent::ParentDir,
            Component::Normal(part) => {
                EncodedPathComponent::Normal(part.as_encoded_bytes().to_vec())
            }
        })
        .collect()
}

fn encode_lifecycle_tuple(key: &TestRunLifecycleKey) -> Result<String> {
    let encoded_db_path = encode_path_components_key(key.store().database_path.as_path());
    serde_json::to_string(&(
        &encoded_db_path,
        key.store().project_id.as_str(),
        key.root_execution_id(),
        key.work_id(),
        key.run_id(),
        key.claim_id(),
    ))
    .context("failed to encode lifecycle index tuple")
}

fn encode_check_or_runtime_tool_tuple(
    owner: Option<&str>,
    mid: Option<&str>,
    tool: &str,
) -> Result<String> {
    serde_json::to_string(&(owner, mid, tool))
        .context("failed to encode check/runtime-tool index tuple")
}

fn encode_store_id_tuple(store: &EngramAuthorityStoreKey, id: &str) -> Result<String> {
    let encoded_db_path = encode_path_components_key(store.database_path.as_path());
    serde_json::to_string(&(&encoded_db_path, store.project_id.as_str(), id))
        .context("failed to encode store-scoped index tuple")
}

const CANONICAL_FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const CANONICAL_FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a_update_bytes(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(CANONICAL_FNV1A_PRIME);
    }
}

fn fnv1a_update_u64(hash: &mut u64, value: u64) {
    fnv1a_update_bytes(hash, &value.to_le_bytes());
}

fn fnv1a_update_json_value(hash: &mut u64, value: &Value) {
    match value {
        Value::Null => fnv1a_update_bytes(hash, &[0x00]),
        Value::Bool(false) => fnv1a_update_bytes(hash, &[0x01, 0x00]),
        Value::Bool(true) => fnv1a_update_bytes(hash, &[0x01, 0x01]),
        Value::Number(num) => {
            if let Some(unsigned) = num.as_u64() {
                fnv1a_update_bytes(hash, &[0x02, 0x00]);
                fnv1a_update_u64(hash, unsigned);
            } else if let Some(signed) = num.as_i64() {
                fnv1a_update_bytes(hash, &[0x02, 0x01]);
                fnv1a_update_bytes(hash, &signed.to_le_bytes());
            } else if let Some(float) = num.as_f64() {
                // Canonicalize IEEE-754 signed zero so `-0.0` and `+0.0` hash
                // identically, matching `serde_json::Value` equality while
                // keeping integer and floating representations distinct.
                let canonical = if float == 0.0 { 0.0_f64 } else { float };
                fnv1a_update_bytes(hash, &[0x02, 0x02]);
                fnv1a_update_u64(hash, canonical.to_bits());
            } else {
                fnv1a_update_bytes(hash, &[0x02, 0x03]);
                let rendered = num.to_string();
                fnv1a_update_u64(hash, rendered.len() as u64);
                fnv1a_update_bytes(hash, rendered.as_bytes());
            }
        }
        Value::String(text) => {
            fnv1a_update_bytes(hash, &[0x03]);
            fnv1a_update_u64(hash, text.len() as u64);
            fnv1a_update_bytes(hash, text.as_bytes());
        }
        Value::Array(items) => {
            fnv1a_update_bytes(hash, &[0x04]);
            fnv1a_update_u64(hash, items.len() as u64);
            for item in items {
                fnv1a_update_json_value(hash, item);
            }
        }
        Value::Object(map) => {
            // Sort keys explicitly so the tag is independent of serde_json's
            // map implementation and stable across compiler/dependency versions.
            fnv1a_update_bytes(hash, &[0x05]);
            fnv1a_update_u64(hash, map.len() as u64);
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            for (key, val) in entries {
                fnv1a_update_u64(hash, key.len() as u64);
                fnv1a_update_bytes(hash, key.as_bytes());
                fnv1a_update_json_value(hash, val);
            }
        }
    }
}

/// Stable, project-controlled FNV-1a tag over a canonical typed encoding of one
/// in-DB JSON `Value`. Independent of `std::hash::Hash` and `serde_json`
/// internal hash layouts so persisted `state_cold_history_index` tags remain
/// stable across toolchain and dependency upgrades.
pub(crate) fn canonical_sighting_value_tag(value: &Value) -> u64 {
    #[cfg(test)]
    if let Some(forced) = crate::persist::TEST_METADATA_UNIT_TAG_OVERRIDE.with(|cell| cell.get()) {
        return forced;
    }
    let mut hash = CANONICAL_FNV1A_OFFSET_BASIS;
    fnv1a_update_json_value(&mut hash, value);
    hash
}

pub(crate) fn encode_sighting_tag_tuple(value: &Value) -> String {
    format!("{:016x}", canonical_sighting_value_tag(value))
}

pub(crate) const ACTIVE_CANDIDATE_TUPLE_KEY: &str = "1";

pub(crate) const ACTIVE_CANDIDATE_FAMILIES: [ColdHistoryIndexFamily; 4] = [
    ColdHistoryIndexFamily::RegActive,
    ColdHistoryIndexFamily::ObsActive,
    ColdHistoryIndexFamily::CmpActive,
    ColdHistoryIndexFamily::NamingActive,
];

/// Returns `true` iff a unit's canonical derived memberships include any
/// inherent-activity family (`RegActive`, `ObsActive`, `CmpActive`, or
/// `NamingActive`). Matches `ExtractedColdHistoryUnit::inherently_active`
/// without re-decoding JSON.
pub(crate) fn memberships_indicate_inherently_active(
    memberships: &BTreeSet<ColdHistoryMembership>,
) -> bool {
    memberships
        .iter()
        .any(|membership| ACTIVE_CANDIDATE_FAMILIES.contains(&membership.family))
}

/// Typed lookup descriptor that maps directly to `(family, field, tuple_key)`
/// using the exact same canonical tuple encoder as indexing.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ColdHistoryQuery<'a> {
    RegRun(&'a str),
    RegCausal(&'a TestRunCausalKey),
    RegCausalExecution(&'a str),
    RegPlainWriter(&'a str),
    ObsLifecycle(&'a TestRunLifecycleKey),
    ObsProducer(&'a str),
    ObsCheck(&'a TestRunCheckBucket),
    ObsRuntimeTool(&'a TestRunRuntimeToolBucket),
    ObsSummaryRun(&'a str),
    ObsArtifactRun(&'a str),
    ObsTerminalByProject(Option<&'a str>),
    ObsTerminalArtifactRun(&'a str),
    ObsUnfinishedArtifactRun(&'a str),
    CmpCausal(&'a TestRunCausalKey),
    CmpCausalExecution(&'a str),
    CmpLifecycle(&'a TestRunLifecycleKey),
    CmpSummaryRun(&'a str),
    CmpArtifactRun(&'a str),
    CmpReferencedRun(&'a str),
    CmpRuntimeTool(&'a TestRunRuntimeToolBucket),
    CmpExecution(&'a str),
    NamingWork(&'a EngramAuthorityStoreKey, &'a str),
    NamingBoundRun(&'a EngramAuthorityStoreKey, &'a str),
    SightingExact(&'a Value),
}

#[allow(dead_code)]
impl ColdHistoryQuery<'_> {
    pub(crate) fn membership(&self) -> Result<ColdHistoryMembership> {
        let (family, tuple_key) = match self {
            Self::RegRun(run_id) => (ColdHistoryIndexFamily::RegRun, encode_str_tuple(run_id)?),
            Self::RegCausal(key) => (ColdHistoryIndexFamily::RegCausal, encode_causal_tuple(key)?),
            Self::RegCausalExecution(exec_id) => (
                ColdHistoryIndexFamily::RegCausalExecution,
                encode_str_tuple(exec_id)?,
            ),
            Self::RegPlainWriter(root) => (
                ColdHistoryIndexFamily::RegPlainWriter,
                encode_str_tuple(root)?,
            ),
            Self::ObsLifecycle(key) => (
                ColdHistoryIndexFamily::ObsLifecycle,
                encode_lifecycle_tuple(key)?,
            ),
            Self::ObsProducer(producer) => (
                ColdHistoryIndexFamily::ObsProducer,
                encode_str_tuple(producer)?,
            ),
            Self::ObsCheck((owner, grant, tool)) => (
                ColdHistoryIndexFamily::ObsCheck,
                encode_check_or_runtime_tool_tuple(owner.as_deref(), grant.as_deref(), tool)?,
            ),
            Self::ObsRuntimeTool((owner, runtime, tool)) => (
                ColdHistoryIndexFamily::ObsRuntimeTool,
                encode_check_or_runtime_tool_tuple(owner.as_deref(), runtime.as_deref(), tool)?,
            ),
            Self::ObsSummaryRun(run_id) => (
                ColdHistoryIndexFamily::ObsSummaryRun,
                encode_str_tuple(run_id)?,
            ),
            Self::ObsArtifactRun(run_id) => (
                ColdHistoryIndexFamily::ObsArtifactRun,
                encode_str_tuple(run_id)?,
            ),
            Self::ObsTerminalByProject(project_id) => (
                ColdHistoryIndexFamily::ObsTerminalByProject,
                encode_opt_str_tuple(*project_id)?,
            ),
            Self::ObsTerminalArtifactRun(run_id) => (
                ColdHistoryIndexFamily::ObsTerminalArtifactRun,
                encode_str_tuple(run_id)?,
            ),
            Self::ObsUnfinishedArtifactRun(run_id) => (
                ColdHistoryIndexFamily::ObsUnfinishedArtifactRun,
                encode_str_tuple(run_id)?,
            ),
            Self::CmpCausal(key) => (ColdHistoryIndexFamily::CmpCausal, encode_causal_tuple(key)?),
            Self::CmpCausalExecution(exec_id) => (
                ColdHistoryIndexFamily::CmpCausalExecution,
                encode_str_tuple(exec_id)?,
            ),
            Self::CmpLifecycle(key) => (
                ColdHistoryIndexFamily::CmpLifecycle,
                encode_lifecycle_tuple(key)?,
            ),
            Self::CmpSummaryRun(run_id) => (
                ColdHistoryIndexFamily::CmpSummaryRun,
                encode_str_tuple(run_id)?,
            ),
            Self::CmpArtifactRun(run_id) => (
                ColdHistoryIndexFamily::CmpArtifactRun,
                encode_str_tuple(run_id)?,
            ),
            Self::CmpReferencedRun(run_id) => (
                ColdHistoryIndexFamily::CmpReferencedRun,
                encode_str_tuple(run_id)?,
            ),
            Self::CmpRuntimeTool((owner, runtime, tool)) => (
                ColdHistoryIndexFamily::CmpRuntimeTool,
                encode_check_or_runtime_tool_tuple(owner.as_deref(), runtime.as_deref(), tool)?,
            ),
            Self::CmpExecution(exec_id) => (
                ColdHistoryIndexFamily::CmpExecution,
                encode_str_tuple(exec_id)?,
            ),
            Self::NamingWork(store, work_id) => (
                ColdHistoryIndexFamily::NamingWork,
                encode_store_id_tuple(store, work_id)?,
            ),
            Self::NamingBoundRun(store, run_id) => (
                ColdHistoryIndexFamily::NamingBoundRun,
                encode_store_id_tuple(store, run_id)?,
            ),
            Self::SightingExact(value) => (
                ColdHistoryIndexFamily::SightingTag,
                encode_sighting_tag_tuple(value),
            ),
        };
        Ok(ColdHistoryMembership::new(family, tuple_key))
    }

    pub(crate) const fn field(&self) -> ColdHistoryField {
        match self {
            Self::RegRun(_)
            | Self::RegCausal(_)
            | Self::RegCausalExecution(_)
            | Self::RegPlainWriter(_) => ColdHistoryField::TestRunRegistrations,
            Self::ObsLifecycle(_)
            | Self::ObsProducer(_)
            | Self::ObsCheck(_)
            | Self::ObsRuntimeTool(_)
            | Self::ObsSummaryRun(_)
            | Self::ObsArtifactRun(_)
            | Self::ObsTerminalByProject(_)
            | Self::ObsTerminalArtifactRun(_)
            | Self::ObsUnfinishedArtifactRun(_) => ColdHistoryField::TestRunObservations,
            Self::CmpCausal(_)
            | Self::CmpCausalExecution(_)
            | Self::CmpLifecycle(_)
            | Self::CmpSummaryRun(_)
            | Self::CmpArtifactRun(_)
            | Self::CmpReferencedRun(_)
            | Self::CmpRuntimeTool(_)
            | Self::CmpExecution(_) => ColdHistoryField::TestRunCompacted,
            Self::NamingWork(_, _) | Self::NamingBoundRun(_, _) => {
                ColdHistoryField::EngramWorkNamingHistory
            }
            Self::SightingExact(_) => ColdHistoryField::EngramSourceSightings,
        }
    }
}

pub(crate) fn extract_registration_memberships(
    row: &TestRunRegistration,
) -> Result<BTreeSet<ColdHistoryMembership>> {
    let mut out = BTreeSet::new();
    let mut error = None;
    for_each_registration_index_membership(row, |membership| {
        if error.is_some() {
            return;
        }
        let encoded = match membership {
            TestRunRegistrationMembership::PlainWriter(root) => {
                encode_str_tuple(root).map(|t| (ColdHistoryIndexFamily::RegPlainWriter, t))
            }
            TestRunRegistrationMembership::Causal(causal) => {
                encode_causal_tuple(&causal).map(|t| (ColdHistoryIndexFamily::RegCausal, t))
            }
            TestRunRegistrationMembership::CausalExecution(exec_id) => {
                encode_str_tuple(exec_id).map(|t| (ColdHistoryIndexFamily::RegCausalExecution, t))
            }
            TestRunRegistrationMembership::Run(run_id) => {
                encode_str_tuple(run_id).map(|t| (ColdHistoryIndexFamily::RegRun, t))
            }
        };
        match encoded {
            Ok((family, tuple_key)) => {
                out.insert(ColdHistoryMembership::new(family, tuple_key));
            }
            Err(err) => error = Some(err),
        }
    });
    if let Some(err) = error {
        return Err(err);
    }
    Ok(out)
}

pub(crate) fn extract_observation_memberships(
    row: &TestRunCommandObservation,
) -> Result<BTreeSet<ColdHistoryMembership>> {
    let mut out = BTreeSet::new();
    let mut error = None;
    for_each_observation_index_membership(row, |membership| {
        if error.is_some() {
            return;
        }
        let encoded = match membership {
            TestRunObservationMembership::Lifecycle(lifecycle) => {
                encode_lifecycle_tuple(&lifecycle)
                    .map(|t| (ColdHistoryIndexFamily::ObsLifecycle, t))
            }
            TestRunObservationMembership::Producer(producer) => {
                encode_str_tuple(producer).map(|t| (ColdHistoryIndexFamily::ObsProducer, t))
            }
            TestRunObservationMembership::Check((owner, grant, tool)) => {
                encode_check_or_runtime_tool_tuple(owner.as_deref(), grant.as_deref(), &tool)
                    .map(|t| (ColdHistoryIndexFamily::ObsCheck, t))
            }
            TestRunObservationMembership::RuntimeTool((owner, runtime, tool)) => {
                encode_check_or_runtime_tool_tuple(owner.as_deref(), runtime.as_deref(), &tool)
                    .map(|t| (ColdHistoryIndexFamily::ObsRuntimeTool, t))
            }
            TestRunObservationMembership::SummaryRun(run_id) => {
                encode_str_tuple(run_id).map(|t| (ColdHistoryIndexFamily::ObsSummaryRun, t))
            }
            TestRunObservationMembership::ArtifactRun(run_id) => {
                encode_str_tuple(run_id).map(|t| (ColdHistoryIndexFamily::ObsArtifactRun, t))
            }
            TestRunObservationMembership::TerminalByProject(project_id) => {
                encode_opt_str_tuple(project_id)
                    .map(|t| (ColdHistoryIndexFamily::ObsTerminalByProject, t))
            }
            TestRunObservationMembership::TerminalArtifactRun(run_id) => encode_str_tuple(run_id)
                .map(|t| (ColdHistoryIndexFamily::ObsTerminalArtifactRun, t)),
            TestRunObservationMembership::UnfinishedArtifactRun(run_id) => encode_str_tuple(run_id)
                .map(|t| (ColdHistoryIndexFamily::ObsUnfinishedArtifactRun, t)),
        };
        match encoded {
            Ok((family, tuple_key)) => {
                out.insert(ColdHistoryMembership::new(family, tuple_key));
            }
            Err(err) => error = Some(err),
        }
    });
    if let Some(err) = error {
        return Err(err);
    }
    Ok(out)
}

pub(crate) fn extract_compacted_memberships(
    row: &TestRunCompacted,
) -> Result<BTreeSet<ColdHistoryMembership>> {
    let mut out = BTreeSet::new();
    let mut error = None;
    for_each_compacted_index_membership(row, |membership| {
        if error.is_some() {
            return;
        }
        let encoded = match membership {
            TestRunCompactedMembership::Causal(causal) => {
                encode_causal_tuple(&causal).map(|t| (ColdHistoryIndexFamily::CmpCausal, t))
            }
            TestRunCompactedMembership::CausalExecution(exec_id) => {
                encode_str_tuple(exec_id).map(|t| (ColdHistoryIndexFamily::CmpCausalExecution, t))
            }
            TestRunCompactedMembership::Lifecycle(lifecycle) => encode_lifecycle_tuple(&lifecycle)
                .map(|t| (ColdHistoryIndexFamily::CmpLifecycle, t)),
            TestRunCompactedMembership::RuntimeTool((owner, runtime, tool)) => {
                encode_check_or_runtime_tool_tuple(owner.as_deref(), runtime.as_deref(), &tool)
                    .map(|t| (ColdHistoryIndexFamily::CmpRuntimeTool, t))
            }
            TestRunCompactedMembership::ArtifactRun(run_id) => {
                encode_str_tuple(run_id).map(|t| (ColdHistoryIndexFamily::CmpArtifactRun, t))
            }
            TestRunCompactedMembership::Execution(exec_id) => {
                encode_str_tuple(exec_id).map(|t| (ColdHistoryIndexFamily::CmpExecution, t))
            }
            TestRunCompactedMembership::SummaryRun(run_id) => {
                encode_str_tuple(run_id).map(|t| (ColdHistoryIndexFamily::CmpSummaryRun, t))
            }
        };
        match encoded {
            Ok((family, tuple_key)) => {
                out.insert(ColdHistoryMembership::new(family, tuple_key));
            }
            Err(err) => error = Some(err),
        }
    });
    if let Some(err) = error {
        return Err(err);
    }
    Ok(out)
}

pub(crate) fn extract_naming_history_memberships(
    row: &EngramWorkNamingHistory,
) -> Result<BTreeSet<ColdHistoryMembership>> {
    let mut out = BTreeSet::new();
    out.insert(ColdHistoryMembership::new(
        ColdHistoryIndexFamily::NamingWork,
        encode_store_id_tuple(&row.store, &row.work_id)?,
    ));
    let mut bound_runs = BTreeSet::<&str>::new();
    if let Some(bound) = &row.acknowledged_root_binding {
        bound_runs.insert(bound.binding.run_id.as_str());
    }
    if let Some(transition) = &row.transition {
        bound_runs.insert(transition.binding.run_id.as_str());
    }
    if let Some(frontier) = &row.frontier {
        bound_runs.insert(frontier.run_id.as_str());
    }
    for run in &row.unresolved_runs {
        bound_runs.insert(run.run_id.as_str());
    }
    for proof in &row.proofs {
        bound_runs.insert(proof.binding.run_id.as_str());
    }
    for retired in &row.retired_runs {
        bound_runs.insert(retired.binding.run_id.as_str());
    }
    for run_id in bound_runs {
        out.insert(ColdHistoryMembership::new(
            ColdHistoryIndexFamily::NamingBoundRun,
            encode_store_id_tuple(&row.store, run_id)?,
        ));
    }
    Ok(out)
}

pub(crate) fn extract_sighting_memberships(value: &Value) -> BTreeSet<ColdHistoryMembership> {
    let mut out = BTreeSet::new();
    out.insert(ColdHistoryMembership::new(
        ColdHistoryIndexFamily::SightingTag,
        encode_sighting_tag_tuple(value),
    ));
    out
}

/// Decoded membership extraction + active classification from one durable
/// `state_metadata_units` entry JSON payload.
pub(crate) struct ExtractedColdHistoryUnit {
    pub(crate) memberships: BTreeSet<ColdHistoryMembership>,
    #[allow(dead_code)]
    pub(crate) inherently_active: bool,
    #[allow(dead_code)]
    pub(crate) referenced_run_ids: BTreeSet<String>,
    #[allow(dead_code)]
    pub(crate) naming_work_key: Option<(EngramAuthorityStoreKey, String)>,
}

pub(crate) fn registration_is_inherently_active(row: &TestRunRegistration) -> bool {
    registration_needs_native_terminal_retention(row)
        || engram_verification_record_tick_eligible(row)
        || registration_has_pending_plain_writer(row)
        || row.settlement_notice_undelivered
}

/// Active-retention predicate for a frozen registration embedded inside a
/// compacted proof (`TestRunCompacted`). Compaction intentionally preserves
/// `settlement_notice_undelivered` when `owning_session_id` is gone and
/// `TestRunVerificationAck::BindingRetry` when `initiating_session_id` is gone,
/// and neither live-registration tick/delivery loop mutates compacted rows; so
/// those two frozen markers alone do not keep a compacted proof permanently
/// active, while live registrations keep full retention above and other active
/// obligations (`Received`, `pending_plain_writer`, pending native completion,
/// external hints, explicit pins) remain protected.
fn embedded_compacted_registration_is_inherently_active(row: &TestRunRegistration) -> bool {
    let verification_requires_active_retention = engram_verification_record_tick_eligible(row)
        && !matches!(
            row.verification_record,
            Some(TestRunVerificationAck::BindingRetry { .. })
        );
    registration_needs_native_terminal_retention(row)
        || verification_requires_active_retention
        || registration_has_pending_plain_writer(row)
}

pub(crate) fn observation_is_inherently_active(row: &TestRunCommandObservation) -> bool {
    observation_is_monitored(row)
        || row.declared_verdict_pending
        || row.summary.ended_at.is_none()
        || !observation_is_terminal(row)
}

pub(crate) fn compacted_is_inherently_active(row: &TestRunCompacted) -> bool {
    !row.compacted
        || row
            .registration
            .as_ref()
            .is_some_and(embedded_compacted_registration_is_inherently_active)
        || row
            .observations
            .iter()
            .any(observation_is_inherently_active)
}

pub(crate) fn naming_history_is_inherently_active(row: &EngramWorkNamingHistory) -> bool {
    row.epoch != ENGRAM_NAMING_HISTORY_EPOCH
        || !row.unresolved_runs.is_empty()
        || !row.retirements.is_empty()
        || row.recovery_reason.is_some()
        || row.proofs.is_empty()
        || row
            .transition
            .as_ref()
            .is_none_or(|transition| transition.phase != EngramAuthorityPhase::Published)
}

pub(crate) fn extract_unit_from_json(
    field: ColdHistoryField,
    value_json: &str,
) -> Result<ExtractedColdHistoryUnit> {
    match field {
        ColdHistoryField::TestRunRegistrations => {
            let row: TestRunRegistration = serde_json::from_str(value_json)
                .context("failed to decode testRunRegistrations unit for cold-history index")?;
            let mut memberships = extract_registration_memberships(&row)?;
            let inherently_active = registration_is_inherently_active(&row);
            if inherently_active {
                memberships.insert(ColdHistoryMembership::new(
                    ColdHistoryIndexFamily::RegActive,
                    ACTIVE_CANDIDATE_TUPLE_KEY.to_owned(),
                ));
            }
            let mut referenced_run_ids = BTreeSet::new();
            referenced_run_ids.insert(row.run_id);
            Ok(ExtractedColdHistoryUnit {
                memberships,
                inherently_active,
                referenced_run_ids,
                naming_work_key: None,
            })
        }
        ColdHistoryField::TestRunObservations => {
            let row: TestRunCommandObservation = serde_json::from_str(value_json)
                .context("failed to decode testRunObservations unit for cold-history index")?;
            let mut memberships = extract_observation_memberships(&row)?;
            let inherently_active = observation_is_inherently_active(&row);
            if inherently_active {
                memberships.insert(ColdHistoryMembership::new(
                    ColdHistoryIndexFamily::ObsActive,
                    ACTIVE_CANDIDATE_TUPLE_KEY.to_owned(),
                ));
            }
            let mut referenced_run_ids = BTreeSet::new();
            referenced_run_ids.insert(row.summary.run_id);
            if let Some(artifact) = row.artifact {
                referenced_run_ids.insert(artifact.run_id);
            }
            Ok(ExtractedColdHistoryUnit {
                memberships,
                inherently_active,
                referenced_run_ids,
                naming_work_key: None,
            })
        }
        ColdHistoryField::TestRunCompacted => {
            let row: TestRunCompacted = serde_json::from_str(value_json)
                .context("failed to decode testRunCompacted unit for cold-history index")?;
            let mut memberships = extract_compacted_memberships(&row)?;
            let inherently_active = compacted_is_inherently_active(&row);
            if inherently_active {
                memberships.insert(ColdHistoryMembership::new(
                    ColdHistoryIndexFamily::CmpActive,
                    ACTIVE_CANDIDATE_TUPLE_KEY.to_owned(),
                ));
            }
            let mut referenced_run_ids = BTreeSet::new();
            referenced_run_ids.insert(row.summary.run_id);
            if let Some(reg) = &row.registration {
                referenced_run_ids.insert(reg.run_id.clone());
            }
            for obs in &row.observations {
                referenced_run_ids.insert(obs.summary.run_id.clone());
                if let Some(artifact) = &obs.artifact {
                    referenced_run_ids.insert(artifact.run_id.clone());
                }
            }
            for run_id in &referenced_run_ids {
                memberships.insert(ColdHistoryMembership::new(
                    ColdHistoryIndexFamily::CmpReferencedRun,
                    encode_str_tuple(run_id)?,
                ));
            }
            Ok(ExtractedColdHistoryUnit {
                memberships,
                inherently_active,
                referenced_run_ids,
                naming_work_key: None,
            })
        }
        ColdHistoryField::EngramWorkNamingHistory => {
            let row: EngramWorkNamingHistory = serde_json::from_str(value_json)
                .context("failed to decode engramWorkNamingHistory unit for cold-history index")?;
            let mut memberships = extract_naming_history_memberships(&row)?;
            let inherently_active = naming_history_is_inherently_active(&row);
            if inherently_active {
                memberships.insert(ColdHistoryMembership::new(
                    ColdHistoryIndexFamily::NamingActive,
                    ACTIVE_CANDIDATE_TUPLE_KEY.to_owned(),
                ));
            }
            let naming_work_key = Some((row.store, row.work_id));
            Ok(ExtractedColdHistoryUnit {
                memberships,
                inherently_active,
                referenced_run_ids: BTreeSet::new(),
                naming_work_key,
            })
        }
        ColdHistoryField::EngramSourceSightings => {
            let row: EngramSourceSightingOwner = serde_json::from_str(value_json)
                .context("failed to decode engramSourceSightings unit for cold-history index")?;
            let memberships = extract_sighting_memberships(&row.0);
            Ok(ExtractedColdHistoryUnit {
                memberships,
                inherently_active: false,
                referenced_run_ids: BTreeSet::new(),
                naming_work_key: None,
            })
        }
    }
}
