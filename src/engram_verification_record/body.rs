// The verification record's body as it goes on the wire: registration,
// root, input, run, one check per stage and the post-run classification,
// and Engram's receipt for it. Does not own building a body from a run's
// files (build.rs) or the record's progress on this host (progress.rs).
// New file, split from engram_verification_record.rs.

use crate::engram_host_adapter::EngramControlWorkBinding;
use crate::engram_source_id::EngramSourceId;
use crate::test_run_committed_input::TestRunCommittedInputOutcome;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct EngramVerificationRecordBody {
    pub(crate) registration: EngramVerificationRecordRegistration,
    pub(crate) input: EngramVerificationRecordInput,
    pub(crate) run: EngramVerificationRecordRun,
    pub(crate) checks: Vec<EngramVerificationRecordCheck>,
    pub(crate) post_run: EngramVerificationRecordPostRun,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngramVerificationRecordRegistration {
    pub(crate) host_run_id: String,
    pub(crate) request_identity: String,
    pub(crate) registered_at: String,
    pub(crate) initiating_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) owning_session_id: Option<String>,
    pub(crate) binding: EngramControlWorkBinding,
    pub(crate) root: EngramVerificationRecordRoot,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngramVerificationRecordRoot {
    pub(crate) workspace_id: String,
    /// Positive and within `i64`, as the producer requires.
    pub(crate) generation: i64,
    pub(crate) state: EngramVerificationRecordRootState,
}

/// A registered run's root was named (bound) when it registered.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramVerificationRecordRootState {
    Named,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum EngramVerificationRecordInput {
    SourceId {
        source_id: EngramSourceId,
    },
    Commit {
        commit: String,
    },
    /// The staged/freeze lane's input. A type only: no staged-lane run emits
    /// a record yet.
    #[allow(dead_code)]
    StagedTree {
        tree: String,
        base_commit: String,
    },
}

impl EngramVerificationRecordInput {
    // Commit-only consumers keep their existing policy after the full body
    // has been rebuilt and its receipt/digest checked by the caller.
    pub(crate) fn clean_commit(&self) -> Option<&str> {
        match self {
            Self::Commit { commit } => Some(commit),
            Self::SourceId { source_id } if source_id.is_clean() => Some(&source_id.commit),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for EngramVerificationRecordInput {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value.get("kind").and_then(Value::as_str) == Some("source_id") {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct SourceInput {
                #[serde(rename = "kind")]
                _kind: String,
                source_id: EngramSourceId,
            }
            let input: SourceInput =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            return Ok(Self::SourceId {
                source_id: input.source_id,
            });
        }
        // Preserve the historical variants' decoding behavior. The new
        // closed branch cannot fall through to a commit-only interpretation.
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum HistoricalInput {
            Commit { commit: String },
            StagedTree { tree: String, base_commit: String },
        }
        match serde_json::from_value(value).map_err(serde::de::Error::custom)? {
            HistoricalInput::Commit { commit } => Ok(Self::Commit { commit }),
            HistoricalInput::StagedTree { tree, base_commit } => {
                Ok(Self::StagedTree { tree, base_commit })
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramVerificationRecordMode {
    Full,
    Focused,
    Live,
}

impl EngramVerificationRecordMode {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Focused => "focused",
            Self::Live => "live",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramVerificationRecordRunOutcome {
    Passed,
    Failed,
    /// The launcher recorded the run as interrupted.
    Indeterminate,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngramVerificationRecordRun {
    pub(crate) mode: EngramVerificationRecordMode,
    /// The launcher invocation, rendered as TermAl's normalised command line
    /// (`engram_verification_record_command_text`).
    pub(crate) command: String,
    pub(crate) started_at: String,
    pub(crate) finished_at: String,
    pub(crate) outcome: EngramVerificationRecordRunOutcome,
}

/// A check's kind on the wire, lowercase as the producer's
/// `VerificationKind` reads it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EngramVerificationRecordCheckKind {
    Test,
    Build,
    Lint,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramVerificationRecordCheckOutcome {
    Passed,
    Failed,
    /// The stage never started.
    NotRun,
    /// The stage was running when the run ended: interrupted.
    Indeterminate,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngramVerificationRecordCheck {
    pub(crate) stage: String,
    pub(crate) check_kind: EngramVerificationRecordCheckKind,
    /// The stage's actual argv as TermAl's normalised command line: the very
    /// text its check fingerprint hashes.
    pub(crate) command: String,
    pub(crate) check_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completed_at: Option<String>,
    pub(crate) outcome: EngramVerificationRecordCheckOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) refs: Vec<String>,
    /// The stage's own numeric test counts, as the launcher recorded them:
    /// non-negative integers only, at most `ENGRAM_VERIFICATION_RECORD_MAX_COUNTS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) counts: Option<BTreeMap<String, u64>>,
}

/// The most count keys the producer admits on one check.
pub(super) const ENGRAM_VERIFICATION_RECORD_MAX_COUNTS: usize = 32;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum EngramVerificationRecordPostRun {
    SourceId(EngramVerificationRecordSourcePostRun),
    Commit(EngramVerificationRecordCommitPostRun),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct EngramVerificationRecordSourcePostRun {
    pub(crate) source_id: EngramSourceId,
}

impl<'de> Deserialize<'de> for EngramVerificationRecordPostRun {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        // A present new field selects strict decoding, including explicit
        // null and mixed legacy fields. It never falls back to Commit.
        if value.get("source_id").is_some() {
            serde_json::from_value(value)
                .map(Self::SourceId)
                .map_err(serde::de::Error::custom)
        } else {
            serde_json::from_value(value)
                .map(Self::Commit)
                .map_err(serde::de::Error::custom)
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngramVerificationRecordCommitPostRun {
    pub(crate) outcome: TestRunCommittedInputOutcome,
    pub(crate) clean_before: bool,
    pub(crate) clean_after: bool,
    /// Paths only; empty, and so left out, for the clean runs the producer
    /// admits today.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dirty_paths: Vec<String>,
    /// No disposition flow exists yet; reserved for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disposition: Option<String>,
}

/// Engram's answer to a `verification_record`: `operation` and `producer`
/// both name the run's own `registered_host_run` object.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngramVerificationRecordReceipt {
    pub(crate) operation: String,
    pub(crate) producer: String,
    pub(crate) verifications: Vec<EngramVerificationRecordVerification>,
    pub(crate) run_outcome: EngramVerificationRecordRunOutcome,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngramVerificationRecordVerification {
    pub(crate) stage: String,
    pub(crate) record_id: String,
}
