// Original native Codex startup custody for explicitly selected causal
// launches (`--request-message-id`). Reuses the same two-phase durable
// registration pair as automatic typed wakes without fabricating observations
// or widening focused command recognition.

use crate::claude::EngramObservationProvenance;
use crate::engram::check::{
    EngramCheckCommand, engram_focused_launcher, engram_network_path,
    engram_observed_focused_launch, engram_worktree_root_path,
};
use crate::engram::host_adapter::sha256_hex;
use crate::engram::turn_checks::{EngramHost, EngramVerificationKind, engram_launcher_words};
use crate::mailbox_test_request::mailbox_test_message_selector_valid;
use crate::session::RuntimeToken;
use crate::state::StateInner;
use crate::test_run::TestRunStageState;
use crate::test_run::causal_request::test_run_request_message_id;
use crate::test_run::named_root::test_run_request_is_committed_input;
use crate::test_run::observations::{TestRunCommandObservation, TestRunObservedArtifact};
use crate::test_run::registration::{TestRunCausalBinding, TestRunRegistration};
use crate::test_run::typed_launch::{
    focused_typed_launcher_plan_matches, full_typed_launcher_plan_matches,
};
use crate::test_run::{TEST_RUN_PATH_MAX_BYTES, TestRunDisk};
use crate::wire::{ApiError, SessionStatus};
use serde_json::Value;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SelectedLauncherMode {
    Full,
    Focused { inner: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectedLauncherSpec {
    pub(crate) script: String,
    pub(crate) script_is_absolute: bool,
    pub(crate) mode: SelectedLauncherMode,
    pub(crate) selector: String,
    pub(crate) detached: bool,
    pub(crate) input: Option<String>,
    pub(crate) notify: Option<String>,
    pub(crate) required_binary_env: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct SelectedLauncherEvidence {
    pub(crate) binding: TestRunCausalBinding,
    pub(crate) runtime: RuntimeToken,
    pub(crate) generation: u64,
    pub(crate) runner_creation_id: String,
    pub(crate) command: EngramCheckCommand,
    pub(crate) cwd: String,
    pub(crate) spec: SelectedLauncherSpec,
    pub(crate) alive: Arc<AtomicBool>,
}

pub(crate) fn selected_codex_process_identity(thread: &str, call: &str) -> String {
    sha256_hex(format!("codex-selected-process:{}:{thread}:{call}", thread.len()).as_bytes())
}

pub(super) fn canonical_launcher_cwd(cwd: &str, command: &EngramCheckCommand) -> Option<PathBuf> {
    let effective = match command.directory.as_deref() {
        Some(directory) if !engram_network_path(directory) => FsPath::new(cwd).join(directory),
        Some(_) => return None,
        None => PathBuf::from(cwd),
    };
    fs::canonicalize(effective).ok()
}

pub(crate) fn stale_selected_launch() -> ApiError {
    ApiError::conflict("original selected launch authority is no longer active; no tests started")
}

/// Uses the existing command recognizers without widening focused command
/// recognition. Relative FULL, same-checkout absolute FULL, and both
/// recognized relative focused spellings pass here; absolute focused returns
/// `None` so registration refuses it with 409 before any stage starts.
pub(crate) fn recognized_selected_launcher_command(line: &str) -> Option<EngramCheckCommand> {
    EngramHost::recognized_check(line)
        .or_else(|| engram_observed_focused_launch(line, &EngramObservationProvenance::Ambient))
        .filter(|command| {
            command.kind == EngramVerificationKind::Test && command.simple && !command.literal_pipe
        })
}

fn is_valid_binary_env_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_uppercase())
        && bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

pub(crate) fn is_selected_check_command(command: &EngramCheckCommand) -> bool {
    parse_selected_launcher_command_inner(command, None).is_some()
}

pub(crate) fn is_selected_codex_launcher_command(line: &str) -> bool {
    recognized_selected_launcher_command(line)
        .is_some_and(|command| is_selected_check_command(&command))
}

pub(crate) fn is_selected_codex_full_command(line: &str) -> bool {
    recognized_selected_launcher_command(line).is_some_and(|command| {
        parse_selected_launcher_command_inner(&command, None)
            .is_some_and(|spec| spec.mode == SelectedLauncherMode::Full)
    })
}

pub(crate) fn parse_selected_launcher_command(
    command: &EngramCheckCommand,
    expected_selector: &str,
) -> Option<SelectedLauncherSpec> {
    parse_selected_launcher_command_inner(command, Some(expected_selector))
}

fn parse_selected_launcher_command_inner(
    command: &EngramCheckCommand,
    expected_selector: Option<&str>,
) -> Option<SelectedLauncherSpec> {
    let words = engram_launcher_words(command)?;
    let script = words.get(1)?;
    let mode_word = words.get(2)?.as_str();
    let script_slash = script.replace('\\', "/");
    let is_relative = matches!(
        script_slash.as_str(),
        "scripts/test-launcher.mjs" | "./scripts/test-launcher.mjs"
    );
    let (is_full, script_is_absolute) = match mode_word {
        "full" if is_relative => (true, false),
        "full"
            if FsPath::new(script).is_absolute()
                && script.len() <= TEST_RUN_PATH_MAX_BYTES
                && !engram_network_path(script)
                && script_slash.ends_with("/scripts/test-launcher.mjs") =>
        {
            (true, true)
        }
        "focused" if is_relative => (false, false),
        _ => return None,
    };

    let outer = &words[3..];
    let mut index = 0usize;
    let mut detached = false;
    let mut input: Option<String> = None;
    let mut selector: Option<String> = None;
    let mut notify: Option<String> = None;
    let mut required_binary_env: Vec<String> = Vec::new();
    let mut seen_item = false;
    let mut seen_next_owner = false;
    let mut seen_next_action = false;

    while let Some(flag) = outer.get(index) {
        if flag == "--" {
            break;
        }
        if flag == "--detach" {
            if detached {
                return None;
            }
            detached = true;
            index += 1;
            continue;
        }
        let value = outer
            .get(index + 1)
            .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))?;
        match flag.as_str() {
            "--input" => {
                if input.is_some() || !matches!(value.as_str(), "commit" | "plain") {
                    return None;
                }
                input = Some(value.clone());
            }
            "--request-message-id" => {
                if selector.is_some() || !mailbox_test_message_selector_valid(value) {
                    return None;
                }
                selector = Some(value.clone());
            }
            "--notify" => {
                if notify.is_some()
                    || value.len() > 256
                    || value.contains(['\r', '\n'])
                    || value.trim().starts_with('-')
                {
                    return None;
                }
                notify = Some(value.clone());
            }
            "--require-binary-env" => {
                if !is_valid_binary_env_name(value) || required_binary_env.contains(value) {
                    return None;
                }
                required_binary_env.push(value.clone());
            }
            "--item" if !is_full => {
                if seen_item || value.len() > 256 || value.contains(['\r', '\n']) {
                    return None;
                }
                seen_item = true;
            }
            "--next-owner" if !is_full => {
                if seen_next_owner
                    || value.len() > 256
                    || value.contains(['\r', '\n'])
                    || value != value.trim()
                    || value.starts_with('-')
                {
                    return None;
                }
                seen_next_owner = true;
            }
            "--next-action" if !is_full => {
                if seen_next_action || value.len() > 2000 || value.contains(['\r', '\n']) {
                    return None;
                }
                seen_next_action = true;
            }
            _ => return None,
        }
        index += 2;
    }

    let selector =
        selector.filter(|value| expected_selector.is_none_or(|expected| value == expected))?;
    let mode = if is_full {
        if index != outer.len() {
            return None;
        }
        SelectedLauncherMode::Full
    } else {
        if seen_next_owner != seen_next_action || outer.get(index).map(String::as_str) != Some("--")
        {
            return None;
        }
        let focused = engram_focused_launcher(&command.program, &command.argv[1..])?.ok()?;
        if focused.detached != detached || focused.input != input.as_deref() {
            return None;
        }
        SelectedLauncherMode::Focused {
            inner: focused.inner.to_vec(),
        }
    };

    Some(SelectedLauncherSpec {
        script: script.clone(),
        script_is_absolute,
        mode,
        selector,
        detached,
        input,
        notify,
        required_binary_env,
    })
}

impl SelectedLauncherEvidence {
    pub(crate) fn validate_current_locked(
        &self,
        inner: &StateInner,
        session: &str,
    ) -> Result<(), ApiError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(stale_selected_launch());
        }
        let Some(record) = inner
            .find_session_index(session)
            .and_then(|index| inner.sessions.get(index))
        else {
            return Err(stale_selected_launch());
        };
        if record.session.status != SessionStatus::Active
            || record.runtime_stop_in_progress
            || record.active_turn_generation != self.generation
            || !record.runtime.matches_runtime_token(&self.runtime)
            || record.federation_native_creation_id != self.runner_creation_id
        {
            return Err(stale_selected_launch());
        }
        let fingerprint = EngramHost::check_fingerprint(&self.command);
        if !inner
            .test_run_observations
            .get(self.binding.execution_id())
            .is_some_and(|row| {
                row.runtime_identity.is_some()
                    && row.summary.ended_at.is_none()
                    && row.declared_native.is_none()
                    && row.summary.owner_session_id.as_deref() == Some(session)
                    && row.summary.project_id == record.session.project_id
                    && row.command_fingerprint == fingerprint
            })
        {
            return Err(stale_selected_launch());
        }
        Ok(())
    }

    pub(crate) fn validate_request(
        &self,
        request: &Value,
        run_directory: &FsPath,
        disk: &TestRunDisk,
    ) -> Result<(), ApiError> {
        let wrong_place = || {
            ApiError::conflict(
                "selected launcher cwd or checkout differs from its request; no tests started",
            )
        };
        let cwd = canonical_launcher_cwd(&self.cwd, &self.command).ok_or_else(wrong_place)?;
        let checkout_root = if self.spec.script_is_absolute {
            fs::canonicalize(engram_worktree_root_path(&cwd)).map_err(|_| wrong_place())?
        } else {
            cwd
        };
        let parent = EngramHost::run_artifact_directory(&checkout_root)
            .and_then(|directory| fs::canonicalize(directory).ok())
            .ok_or_else(wrong_place)?;
        if run_directory.parent() != Some(parent.as_path())
            || fs::canonicalize(&disk.worktree).ok().as_ref() != Some(&checkout_root)
        {
            return Err(wrong_place());
        }
        if self.spec.script_is_absolute {
            let expected_script =
                fs::canonicalize(checkout_root.join("scripts/test-launcher.mjs")).ok();
            let actual_script = fs::canonicalize(&self.spec.script).ok();
            if expected_script.is_none() || actual_script != expected_script {
                return Err(ApiError::conflict(
                    "selected launcher script belongs to another checkout; no tests started",
                ));
            }
        }
        if test_run_request_message_id(request)? != Some(self.spec.selector.as_str()) {
            return Err(ApiError::conflict(
                "selected launcher selector differs from its immutable request; no tests started",
            ));
        }
        let input_matches = match self.spec.input.as_deref() {
            Some("commit") => test_run_request_is_committed_input(request),
            Some("plain") => !test_run_request_is_committed_input(request),
            Some(_) => false,
            None => true,
        };
        let notify_matches = match (request.get("notifyTo"), self.spec.notify.as_deref()) {
            (None | Some(Value::Null), None) => true,
            (Some(Value::String(actual)), Some(expected)) => actual.trim() == expected.trim(),
            _ => false,
        };
        let required_env_matches = request
            .get("requiredBinaryEnv")
            .map(|value| {
                value.as_array().is_some_and(|items| {
                    items.len() == self.spec.required_binary_env.len()
                        && items
                            .iter()
                            .zip(&self.spec.required_binary_env)
                            .all(|(actual, expected)| actual.as_str() == Some(expected.as_str()))
                })
            })
            .unwrap_or_else(|| self.spec.required_binary_env.is_empty());
        if !input_matches
            || !notify_matches
            || !required_env_matches
            || request.get("detached").and_then(Value::as_bool) != Some(self.spec.detached)
            || request.get("scope").is_some()
            || request.get("liveEngram").is_some()
            || !disk.results.as_ref().is_some_and(|results| {
                results.terminal_state.is_none()
                    && results.ended.is_none()
                    && results.current_stage.is_none()
                    && request
                        .get("stages")
                        .and_then(Value::as_array)
                        .is_some_and(|plan| {
                            results.stages.len() == plan.len()
                                && results.stages.iter().zip(plan).all(|(actual, expected)| {
                                    expected["name"].as_str() == Some(actual.name.as_str())
                                })
                        })
                    && results.stages.iter().all(|stage| {
                        stage.state == TestRunStageState::Unrun
                            && stage.started_at.is_none()
                            && stage.ended_at.is_none()
                            && stage.exit_code.is_none()
                    })
            })
        {
            return Err(ApiError::conflict(
                "selected launcher requires an original launch matching its command before any stage; no tests started",
            ));
        }
        let plan_matches = request
            .get("stages")
            .and_then(Value::as_array)
            .is_some_and(|stages| match &self.spec.mode {
                SelectedLauncherMode::Full => {
                    request.get("full").and_then(Value::as_bool) == Some(true)
                        && full_typed_launcher_plan_matches(stages)
                }
                SelectedLauncherMode::Focused { inner } => {
                    request.get("full").and_then(Value::as_bool) == Some(false)
                        && focused_typed_launcher_plan_matches(stages, inner)
                }
            });
        if !plan_matches {
            return Err(ApiError::conflict(
                "selected launcher request differs from its original command or standard full plan; no tests started",
            ));
        }
        Ok(())
    }

    pub(crate) fn observation(
        &self,
        inner: &StateInner,
        registration: &TestRunRegistration,
    ) -> Result<TestRunCommandObservation, ApiError> {
        let artifact = TestRunObservedArtifact {
            run_id: registration.run_id.clone(),
            run_directory: registration.run_directory.clone(),
            request_identity: Some(registration.request_identity.clone()),
            terminal_digest: None,
        };
        let mut observation = inner
            .test_run_observations
            .get(self.binding.execution_id())
            .filter(|row| {
                row.runtime_identity.is_some()
                    && row.summary.ended_at.is_none()
                    && row.declared_native.is_none()
                    && row.summary.owner_session_id.as_deref()
                        == Some(registration.initiating_session_id.as_str())
                    && row.summary.project_id == registration.project_id
                    && row.command_fingerprint == EngramHost::check_fingerprint(&self.command)
                    && row
                        .artifact
                        .as_ref()
                        .is_none_or(|current| current == &artifact)
            })
            .cloned()
            .ok_or_else(stale_selected_launch)?;
        observation.summary.worktree = registration.worktree.clone();
        observation.artifact = Some(artifact);
        observation.native_completion_refusal = None;
        Ok(observation)
    }
}
