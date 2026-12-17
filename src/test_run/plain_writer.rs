// Detached worker interference is independent of provider observations and
// credit. At boot only durable registrations can supply original custody.
use super::disk::{
    plain_worker_terminal, test_run_locator_identity, test_run_native_path_key, test_run_preset,
};
use super::named_root::test_run_request_is_committed_input;
use super::{
    TEST_RUN_JSON_MAX_BYTES, TestRunPreset, TestRunRegistration, plain_writer_root,
    test_run_display_path, test_run_path_key, test_run_registration_identity,
};
use crate::host_reads::bounded_file_read::read_bounded_file_versioned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::Path};

/// Missing on pre-upgrade rows, a string for a known writer, explicit null
/// after release. An unavailable original request leaves only a precautionary
/// fence. Recheck it on the next boot or exact scan, even for a running run.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum PlainWriter {
    #[default]
    #[serde(skip)]
    Legacy,
    Unclassified {
        root: String,
    },
    Active(String),
    Inactive,
}

impl PlainWriter {
    // Only exact evidence can change this row. Once classified, a worker
    // requires its own terminal. Exclusions need no result file.
    pub(super) fn after_read(&self, plain: bool, finished: bool) -> Option<Self> {
        match self {
            Self::Unclassified { .. } if !plain => Some(Self::Inactive),
            Self::Unclassified { .. } | Self::Active(_) if finished => Some(Self::Inactive),
            Self::Unclassified { root } => Some(Self::Active(root.clone())),
            _ => None,
        }
    }

    pub(super) fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }

    pub(super) fn root(&self) -> Option<&String> {
        match self {
            Self::Active(root) | Self::Unclassified { root } => Some(root),
            Self::Legacy | Self::Inactive => None,
        }
    }

    // Classification and terminal retention can advance during ACK readback.
    // Neither can change a known writer into a different writer.
    pub(super) fn compatible_with(&self, expected: &Self) -> bool {
        matches!(self, Self::Inactive | Self::Legacy)
            || expected.is_legacy()
            || self.root() == expected.root()
    }
}

pub(super) fn is_plain_worker(request: &Value, preset: TestRunPreset) -> bool {
    preset == TestRunPreset::Focused
        && request.get("detached").and_then(Value::as_bool) == Some(true)
        && !test_run_request_is_committed_input(request)
        // The registration identity treats a null scope as absent.
        && request.get("scope").is_none_or(Value::is_null)
        && request.pointer("/stages/0/name").and_then(Value::as_str) == Some("focused")
}

fn read_json(path: &Path) -> Option<Value> {
    let (bytes, _) = read_bounded_file_versioned(path, TEST_RUN_JSON_MAX_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}

impl TestRunRegistration {
    pub(super) fn matches_artifact_identity(
        &self,
        locator: Option<&str>,
        directory: &str,
        owner: Option<&str>,
        request: Option<&str>,
    ) -> bool {
        locator.is_some()
            && self.locator_identity.as_deref() == locator
            && test_run_path_key(&self.run_directory) == test_run_path_key(directory)
            && owner == Some(self.initiating_session_id.as_str())
            && request == Some(self.request_identity.as_str())
    }

    // Before construction of the registration index, outside StateInner.
    // A session binding alone says nothing about the request's input mode.
    pub(crate) fn restore_plain_writer(&mut self, id: &str) {
        if matches!(self.pending_plain_writer, PlainWriter::Inactive)
            || self.run_id != id
            || self.preset != TestRunPreset::Focused
            || self.detached != Some(true)
            || self.stage_names.first().map(String::as_str) != Some("focused")
            || self.named_root.is_some()
            || self.declared_native.is_some()
            || self.causal_binding.is_some()
            || self.locator_identity.as_deref().is_none_or(str::is_empty)
            || self.request_identity.is_empty()
            || self.initiating_session_id.is_empty()
            || self.worktree.is_empty()
        {
            return;
        }
        let dir = Path::new(&self.run_directory);
        let worktree = Path::new(&self.worktree);
        if self.pending_plain_writer.is_legacy() {
            let canonical = fs::canonicalize(worktree).ok();
            self.pending_plain_writer = PlainWriter::Unclassified {
                root: plain_writer_root(canonical.as_deref().unwrap_or(worktree)),
            };
        }
        let Ok(canonical) = fs::canonicalize(dir) else {
            return;
        };
        let locator = test_run_native_path_key(&canonical);
        if self.locator_identity.as_ref() != Some(&locator)
            || canonical.file_name().and_then(|name| name.to_str()) != Some(id)
        {
            return;
        }
        let Some(request) = read_json(&canonical.join("request.json")) else {
            return;
        };
        if request["runId"].as_str() != Some(id)
            || request["detached"].as_bool() != Some(true)
            || test_run_preset(&request) != self.preset
            || request["root"]
                .as_str()
                .is_none_or(|root| test_run_display_path(Path::new(root)) != self.worktree)
            || !self.matches_artifact_identity(
                Some(&locator),
                &test_run_display_path(&canonical),
                request["owner"].as_str(),
                test_run_registration_identity(&request).ok().as_deref(),
            )
        {
            return;
        }
        let plain = is_plain_worker(&request, self.preset);
        let finished = plain
            && read_json(&canonical.join("results.json"))
                .is_some_and(|results| plain_worker_terminal(&canonical, id, &results));
        if test_run_locator_identity(dir).as_ref() == Some(&locator)
            && let Some(next) = self.pending_plain_writer.after_read(plain, finished)
        {
            self.pending_plain_writer = next;
        }
    }
}
