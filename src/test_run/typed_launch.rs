// Original native Codex startup custody. The launch stamp requires this
// proof, but cannot supply it. Only the registration and its linked
// observation survive the current turn.
use crate::api::run_blocking_api;
use crate::claude::EngramObservationProvenance;
use crate::codex::CodexLauncherLocator;
use crate::engram::check::{
    EngramCheckCommand, engram_focused_launcher_words, engram_network_path, engram_program_name,
};
use crate::engram::turn_checks::ENGRAM_TURN_CHECK_LIMIT;
use crate::engram::turn_checks::EngramHost;
use crate::engram::turn_checks::engram_launcher_words;
use crate::engram::verification_record::engram_verification_record_row_matches;
use crate::mailbox_relay::{
    MailboxRelayDispatchAuthority, MailboxRelayLocator, MailboxRelayPrincipal,
};
use crate::mailboxes::mailbox_api_error;
use crate::runtime::MailboxNotificationDelivery;
use crate::session::RuntimeToken;
use crate::state::{AppState, StateInner};
use crate::test_run::TestRunStageState;
use crate::test_run::causal_completion::read_native_completion_unit;
#[cfg(test)]
use crate::test_run::causal_request::TestRunCausalAdmission;
use crate::test_run::compaction::TestRunCompacted;
use crate::test_run::named_root::test_run_request_is_committed_input;
use crate::test_run::observations::{
    TestRunCommandObservation, TestRunCommandOrigin, TestRunObservedArtifact,
};
use crate::test_run::registration::{
    TEST_RUN_REGISTRATION_DURABILITY_BUDGET, TestRunCausalBinding, TestRunRegistration,
};
use crate::test_run::{
    TEST_RUN_PATH_MAX_BYTES, TestRunDisk, test_run_display_path, test_run_path_key,
};
use crate::wire::{ApiError, SessionStatus};
use anyhow::{Result, anyhow};
#[cfg(test)]
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Clone, Debug)]
struct TypedLauncherStart {
    execution_id: String,
    command: EngramCheckCommand,
    cwd: String,
    output: CodexLauncherLocator,
}

#[derive(Clone, Debug)]
pub(crate) struct TypedTestLaunchTurn {
    pub(crate) stamp: Uuid,
    runtime: RuntimeToken,
    generation: u64,
    request: TypedLauncherRequest,
    starts: HashMap<String, TypedLauncherStart>,
    changed: Arc<Notify>,
}

impl TypedTestLaunchTurn {
    pub(crate) fn new(
        runtime: RuntimeToken,
        generation: u64,
        request: TypedLauncherRequest,
    ) -> Self {
        Self {
            stamp: Uuid::new_v4(),
            runtime,
            generation,
            request,
            starts: HashMap::new(),
            changed: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn wake_waiters(&self) {
        self.changed.notify_waiters();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TypedLauncherEvidence {
    pub(crate) binding: TestRunCausalBinding,
    pub(crate) request: TypedLauncherRequest,
    locator: PathBuf,
    command: EngramCheckCommand,
    cwd: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TypedLauncherRequest {
    pub(crate) runner: MailboxRelayPrincipal,
    pub(crate) selector: String,
}

impl AppState {
    pub(crate) fn typed_launcher_handoff_request(
        &self,
        notification: Option<&MailboxNotificationDelivery>,
        relay: Option<&MailboxRelayDispatchAuthority>,
    ) -> Result<Option<TypedLauncherRequest>, ApiError> {
        if let Some(relay) = relay {
            return if relay.typed_test_request {
                Ok(Some(TypedLauncherRequest {
                    selector: MailboxRelayLocator::encode(
                        &relay.wake.conversation.home,
                        &relay.wake.message_id,
                        true,
                    )?,
                    runner: relay.wake.target.clone(),
                }))
            } else {
                Ok(None)
            };
        }
        let Some(notification) =
            notification.filter(|notification| notification.typed_test_request)
        else {
            return Ok(None);
        };
        let runner = self
            .native_mailbox_relay_descriptor(&notification.session_id)?
            .principal;
        let storage_key = self
            .local_mailbox_storage_key(&notification.session_id, &notification.mailbox_id)
            .map_err(mailbox_api_error)?
            .ok_or_else(|| {
                ApiError::conflict("original local mailbox membership is unavailable")
            })?;
        let connection = self.mailbox_store.connection().map_err(mailbox_api_error)?;
        let selector: String = connection.query_row(
            "SELECT id FROM mailbox_messages WHERE mailbox_id=?1 AND sequence=?2 AND target_session_id=?3 AND test_request_json IS NOT NULL",
            rusqlite::params![notification.mailbox_id, notification.through_sequence, storage_key],
            |row| row.get(0),
        ).map_err(|error| mailbox_api_error(error.into()))?;
        Ok(Some(TypedLauncherRequest { runner, selector }))
    }
}

pub(crate) fn current_typed_launch_turn<'a>(
    inner: &'a StateInner,
    session: &str,
) -> Option<&'a TypedTestLaunchTurn> {
    let record = inner.sessions.get(inner.find_session_index(session)?)?;
    let turn = inner.test_runs.typed_launch_turns.get(session)?;
    (record.session.status == SessionStatus::Active
        && !record.runtime_stop_in_progress
        && record.active_turn_generation == turn.generation
        && record.runtime.matches_runtime_token(&turn.runtime)
        && record.federation_native_creation_id == turn.request.runner.native_creation_id)
        .then_some(turn)
}

fn ready_typed_launcher_locked(
    inner: &StateInner,
    turn: &TypedTestLaunchTurn,
    key: &str,
) -> Result<Option<TypedLauncherEvidence>, ApiError> {
    let mut starts = turn.starts.values().filter(|start| {
        !start.output.invalid
            && start
                .output
                .locator
                .as_ref()
                .is_some_and(|path| test_run_path_key(&test_run_display_path(path)) == key)
    });
    let Some(start) = starts.next() else {
        return Ok(None);
    };
    if starts.next().is_some() {
        return Err(ApiError::conflict(
            "typed launch has more than one original RUN observation; no tests started",
        ));
    }
    Ok(inner
        .test_run_observations
        .contains_key(&start.execution_id)
        .then(|| TypedLauncherEvidence {
            binding: TestRunCausalBinding::TypedWake {
                launch_stamp: turn.stamp,
                execution_id: start.execution_id.clone(),
            },
            request: turn.request.clone(),
            locator: start.output.locator.clone().expect("matched RUN locator"),
            command: start.command.clone(),
            cwd: start.cwd.clone(),
        }))
}

impl TestRunCausalBinding {
    pub(crate) fn launch_stamp(&self) -> Option<Uuid> {
        match self {
            Self::TypedWake { launch_stamp, .. } => Some(*launch_stamp),
            Self::SelectedLaunch { .. } => None,
        }
    }

    pub(crate) fn execution_id(&self) -> &str {
        match self {
            Self::TypedWake { execution_id, .. } | Self::SelectedLaunch { execution_id, .. } => {
                execution_id
            }
        }
    }

    pub(crate) fn selected_process_identity(&self) -> Option<&str> {
        match self {
            Self::TypedWake { .. } => None,
            Self::SelectedLaunch {
                process_identity, ..
            } => process_identity.as_deref(),
        }
    }

    pub(crate) fn matches_selected_process_identity(&self, provided_process: Option<&str>) -> bool {
        match self {
            Self::TypedWake { .. } => true,
            Self::SelectedLaunch {
                process_identity, ..
            } => process_identity.is_some() && process_identity.as_deref() == provided_process,
        }
    }

    /// Public registration/query wire view, omitting internal replay discriminators.
    pub(crate) fn public_wire(&self) -> Self {
        match self {
            Self::TypedWake {
                launch_stamp,
                execution_id,
            } => Self::TypedWake {
                launch_stamp: *launch_stamp,
                execution_id: execution_id.clone(),
            },
            Self::SelectedLaunch { execution_id, .. } => Self::SelectedLaunch {
                execution_id: execution_id.clone(),
                process_identity: None,
            },
        }
    }
}

pub(crate) fn validate_retained_causal_binding_for_request(
    earlier: &TestRunRegistration,
    typed_stamp: Option<Uuid>,
    provided_process: Option<&str>,
) -> Result<(), ApiError> {
    if earlier
        .causal_binding
        .as_ref()
        .and_then(TestRunCausalBinding::launch_stamp)
        != typed_stamp
    {
        return Err(ApiError::conflict(
            "original typed registration changed; no tests started",
        ));
    }
    match earlier.causal_binding.as_ref() {
        Some(binding @ TestRunCausalBinding::SelectedLaunch { .. })
            if !binding.matches_selected_process_identity(provided_process) =>
        {
            Err(ApiError::conflict(
                "selected registration replay does not match the original Codex command identity; no tests started",
            ))
        }
        None if provided_process.is_some() => Err(ApiError::conflict(
            "an existing unbound run cannot adopt a Codex launch binding",
        )),
        _ => Ok(()),
    }
}

pub(crate) fn stale_typed_launch() -> ApiError {
    ApiError::conflict("original typed launch authority is no longer active; no tests started")
}

pub(crate) fn typed_registration_matches_observation(
    registration: &TestRunRegistration,
    observation: &TestRunCommandObservation,
) -> bool {
    registration.causal_binding.as_ref().is_some_and(|binding| {
        observation.execution_id == binding.execution_id()
            && observation.runtime_identity.is_some()
            && test_run_path_key(&observation.summary.worktree)
                == test_run_path_key(&registration.worktree)
            && engram_verification_record_row_matches(observation, registration)
    })
}

pub(crate) fn typed_registration_pair_is_durable(
    connection: &rusqlite::Connection,
    expected: &TestRunRegistration,
) -> Result<bool> {
    let Some(binding) = expected.causal_binding.as_ref() else {
        return Ok(false);
    };
    // The persistence fence provides one read snapshot for both keyed rows.
    debug_assert!(!connection.is_autocommit());
    let registration: Option<TestRunRegistration> =
        read_native_completion_unit(connection, "testRunRegistrations", &expected.run_id)
            .map_err(|error| anyhow!(error.message))?;
    if registration.is_none() {
        let compacted: Option<TestRunCompacted> =
            read_native_completion_unit(connection, "testRunCompacted", &expected.run_id)
                .map_err(|error| anyhow!(error.message))?;
        return Ok(compacted.is_some_and(|row| {
            row.compacted
                && row.summary.run_id == expected.run_id
                && row.registration.as_ref().is_some_and(|registration| {
                    registration.matches_typed_registration_snapshot(expected)
                        && row.observations.iter().any(|observation| {
                            typed_registration_matches_observation(registration, observation)
                        })
                })
        }));
    }
    let observation: Option<TestRunCommandObservation> =
        read_native_completion_unit(connection, "testRunObservations", binding.execution_id())
            .map_err(|error| anyhow!(error.message))?;
    Ok(registration.is_some_and(|registration| {
        registration.matches_typed_registration_snapshot(expected)
            && observation.is_some_and(|observation| {
                typed_registration_matches_observation(&registration, &observation)
            })
    }))
}

impl TypedLauncherEvidence {
    pub(crate) fn validate_current_locked(
        &self,
        inner: &StateInner,
        session: &str,
    ) -> Result<(), ApiError> {
        let turn = current_typed_launch_turn(inner, session)
            .filter(|turn| {
                Some(turn.stamp) == self.binding.launch_stamp() && turn.request == self.request
            })
            .ok_or_else(stale_typed_launch)?;
        let mut starts = turn.starts.values().filter(|start| {
            !start.output.invalid && start.output.locator.as_ref() == Some(&self.locator)
        });
        if !starts.next().is_some_and(|start| {
            start.execution_id == self.binding.execution_id()
                && start.command == self.command
                && start.cwd == self.cwd
        }) || starts.next().is_some()
        {
            return Err(stale_typed_launch());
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
                "typed launcher cwd or original RUN directory differs from its request",
            )
        };
        let cwd = fs::canonicalize(&self.cwd).map_err(|_| wrong_place())?;
        let parent = EngramHost::run_artifact_directory(&cwd)
            .and_then(|directory| fs::canonicalize(directory).ok())
            .ok_or_else(wrong_place)?;
        if fs::canonicalize(&self.locator).ok().as_deref() != Some(run_directory)
            || run_directory.parent() != Some(parent.as_path())
            || fs::canonicalize(&disk.worktree).ok().as_ref() != Some(&cwd)
        {
            return Err(wrong_place());
        }
        if !test_run_request_is_committed_input(request)
            || request.get("detached").and_then(Value::as_bool) != Some(false)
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
                "typed launcher requires an original foreground committed launch before any stage",
            ));
        }
        let plan_matches = request
            .get("stages")
            .and_then(Value::as_array)
            .is_some_and(|stages| {
                if EngramHost::is_full_launcher(&self.command) {
                    request.get("full").and_then(Value::as_bool) == Some(true)
                        && self
                            .command
                            .argv
                            .get(3..)
                            .is_some_and(|args| args == ["--input", "commit"])
                        && full_typed_launcher_plan_matches(stages)
                } else if let Some(Ok(argv)) =
                    engram_focused_launcher_words(&self.command.program, &self.command.argv[1..])
                {
                    request.get("full").and_then(Value::as_bool) == Some(false)
                        && focused_typed_launcher_plan_matches(stages, argv)
                } else {
                    false
                }
            });
        if !plan_matches {
            return Err(ApiError::conflict(
                "typed launcher request differs from its original command or standard full plan",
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
            .ok_or_else(stale_typed_launch)?;
        observation.summary.worktree = registration.worktree.clone();
        observation.artifact = Some(artifact);
        observation.native_completion_refusal = None;
        Ok(observation)
    }
}

pub(crate) fn typed_full_helper_args() -> &'static [Value] {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct HelperPlan {
        timeout_ms: u64,
        files: Vec<Value>,
    }
    static ARGS: std::sync::LazyLock<Vec<Value>> = std::sync::LazyLock::new(|| {
        let plan: HelperPlan =
            serde_json::from_str(include_str!("../../scripts/test-launcher-helper-plan.json"))
                .expect("checked-in launcher helper plan");
        let mut args = vec![
            json!("--test"),
            json!("--test-force-exit"),
            json!(format!("--test-timeout={}", plan.timeout_ms)),
        ];
        args.extend(plan.files);
        args
    });
    &ARGS
}

pub(crate) fn focused_typed_launcher_plan_matches(stages: &[Value], argv: &[String]) -> bool {
    let [stage] = stages else {
        return false;
    };
    stage.as_object().is_some_and(|fields| {
        fields
            .keys()
            .all(|key| matches!(key.as_str(), "name" | "command" | "args" | "cwd"))
    }) && stage["name"].as_str() == Some("focused")
        && stage["command"].as_str() == argv.first().map(String::as_str)
        && stage["args"] == json!(&argv[1..])
        && stage.get("cwd").is_none_or(|cwd| cwd.as_str() == Some("."))
}

pub(crate) fn full_typed_launcher_plan_matches(stages: &[Value]) -> bool {
    let [fmt, check, typescript, helpers, rust, vitest] = stages else {
        return false;
    };
    // These fields alter the executed arguments and the reported UI coverage.
    let reports = [
        None,
        None,
        None,
        Some("node-test-events"),
        Some("unavailable"),
        Some("vitest-json"),
    ];
    if !stages
        .iter()
        .zip(reports)
        .all(|(stage, report)| stage.get("durationReport") == report.map(Value::from).as_ref())
        || stages[..5]
            .iter()
            .any(|stage| stage.get("uiProjects").is_some())
        || vitest["uiProjects"] != "all"
    {
        return false;
    }
    let stage = |stage: &Value, name: &str, program: &str, args: &[&str], cwd: &str| {
        stage["name"].as_str() == Some(name)
            && stage["command"]
                .as_str()
                .is_some_and(|command| engram_program_name(command) == program)
            && stage["args"] == json!(args)
            && stage
                .get("cwd")
                .map_or(cwd == ".", |path| path.as_str() == Some(cwd))
    };
    let helpers_match = helpers["name"].as_str() == Some("node-helper-tests")
        && helpers["command"].as_str() == typescript["command"].as_str()
        && helpers
            .get("cwd")
            .is_none_or(|cwd| cwd.as_str() == Some("."))
        && helpers["args"].as_array().map(Vec::as_slice) == Some(typed_full_helper_args());
    let rust_matches = if cfg!(windows) {
        stage(
            rust,
            "rust-tests",
            "bash",
            &["-c", "exec scripts/test-rust.sh"],
            ".",
        )
    } else {
        stage(rust, "rust-tests", "sh", &["scripts/test-rust.sh"], ".")
    };
    stage(fmt, "fmt", "cargo", &["fmt", "--check"], ".")
        && stage(check, "cargo-check", "cargo", &["check"], ".")
        && stage(
            typescript,
            "typescript",
            "node",
            &["node_modules/typescript/bin/tsc", "--noEmit"],
            "ui",
        )
        && helpers_match
        && rust_matches
        && vitest["command"] == typescript["command"]
        && stage(
            vitest,
            "vitest",
            "node",
            &["node_modules/vitest/vitest.mjs", "run"],
            "ui",
        )
}

impl AppState {
    #[cfg(test)]
    pub(crate) fn test_ready_typed_launcher(
        &self,
        session: &str,
        stamp: Uuid,
        run_directory: &str,
    ) -> Result<TypedLauncherEvidence, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let turn = current_typed_launch_turn(&inner, session)
            .filter(|turn| turn.stamp == stamp)
            .ok_or_else(stale_typed_launch)?;
        ready_typed_launcher_locked(&inner, turn, &test_run_path_key(run_directory))?
            .ok_or_else(|| ApiError::conflict("test fixture has no ready typed launcher evidence"))
    }

    #[cfg(test)]
    pub(crate) fn typed_launch_stamp(&self, session: &str) -> Option<Uuid> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        current_typed_launch_turn(&inner, session).map(|turn| turn.stamp)
    }

    pub(crate) fn invalidate_typed_codex_launcher_output(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        key: &str,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if let Some(turn) = inner.test_runs.typed_launch_turns.get_mut(session)
            && &turn.runtime == runtime
            && Some(turn.generation) == generation
            && let Some(start) = turn.starts.get_mut(key)
        {
            start.output.invalid = true;
            turn.changed.notify_waiters();
        }
    }

    /// Called only by the router for explicitly addressed, confirmed Codex
    /// thread/turn frames. It does not consult the measured check set.
    pub(crate) fn observe_typed_codex_launcher_frame(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        method: &str,
        frame: &Value,
    ) {
        let key = match method {
            "item/started"
                if frame.pointer("/params/item/type").and_then(Value::as_str)
                    == Some("commandExecution") =>
            {
                frame.pointer("/params/item/id")
            }
            "item/commandExecution/outputDelta" => frame.pointer("/params/itemId"),
            _ => return,
        };
        let Some(key) = key
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty() && key.len() <= 256)
        else {
            return;
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(turn) = current_typed_launch_turn(&inner, session)
            .filter(|turn| &turn.runtime == runtime && Some(turn.generation) == generation)
        else {
            return;
        };
        if method == "item/started" {
            let Some(command) = frame
                .pointer("/params/item/command")
                .and_then(Value::as_str)
                .filter(|text| text.len() <= 8192)
                .and_then(EngramHost::recognized_check)
                .filter(|command| command.simple && !command.literal_pipe)
            else {
                return;
            };
            let Some(words) = engram_launcher_words(&command) else {
                return;
            };
            if !words.get(1).is_some_and(|script| {
                matches!(
                    script.replace('\\', "/").as_str(),
                    "scripts/test-launcher.mjs" | "./scripts/test-launcher.mjs"
                )
            }) || !matches!(words.get(2).map(String::as_str), Some("full" | "focused"))
            {
                return;
            }
            let Some(cwd) = frame
                .pointer("/params/item/cwd")
                .and_then(Value::as_str)
                .filter(|cwd| {
                    FsPath::new(cwd).is_absolute()
                        && cwd.len() <= TEST_RUN_PATH_MAX_BYTES
                        && !engram_network_path(cwd)
                })
            else {
                return;
            };
            let index = inner
                .find_session_index(session)
                .expect("active typed launch session");
            let origin = TestRunCommandOrigin::capture(
                &inner,
                index,
                &EngramObservationProvenance::Runtime {
                    token: runtime.clone(),
                    turn_generation: turn.generation,
                },
                key,
            );
            let execution_id = origin.execution_id();
            let turn = inner
                .test_runs
                .typed_launch_turns
                .get_mut(session)
                .expect("current typed launch");
            if let Some(prior) = turn.starts.get_mut(key) {
                if prior.command != command
                    || prior.cwd != cwd
                    || prior.execution_id != execution_id
                {
                    prior.output.invalid = true;
                }
            } else if turn.starts.len() < ENGRAM_TURN_CHECK_LIMIT {
                turn.starts.insert(
                    key.to_owned(),
                    TypedLauncherStart {
                        execution_id,
                        command,
                        cwd: cwd.to_owned(),
                        output: CodexLauncherLocator::default(),
                    },
                );
            }
            turn.changed.notify_waiters();
        } else if let Some(delta) = frame.pointer("/params/delta").and_then(Value::as_str) {
            let turn = inner
                .test_runs
                .typed_launch_turns
                .get_mut(session)
                .expect("current typed launch");
            if let Some(start) = turn.starts.get_mut(key) {
                start.output.append(delta, true);
                turn.changed.notify_waiters();
            }
        }
    }

    pub(crate) async fn wait_for_typed_launcher(
        &self,
        session: &str,
        stamp: Uuid,
        run_directory: &str,
    ) -> Result<TypedLauncherEvidence, ApiError> {
        let key = test_run_path_key(run_directory);
        tokio::time::timeout(TEST_RUN_REGISTRATION_DURABILITY_BUDGET, async {
            loop {
                let state = self.clone();
                let session = session.to_owned();
                let key = key.clone();
                let readiness = run_blocking_api(move || {
                    let inner = state.inner.lock().expect("state mutex poisoned");
                    let turn = current_typed_launch_turn(&inner, &session)
                        .filter(|turn| turn.stamp == stamp)
                        .ok_or_else(stale_typed_launch)?;
                    if let Some(evidence) = ready_typed_launcher_locked(&inner, turn, &key)? {
                        return Ok(std::ops::ControlFlow::Break(evidence));
                    }
                    // Subscribe while holding the same lock as the frame writer so a
                    // locator published during the handoff to Tokio cannot be lost.
                    let mut changed = Box::pin(turn.changed.clone().notified_owned());
                    changed.as_mut().enable();
                    Ok(std::ops::ControlFlow::Continue(changed))
                })
                .await?;
                match readiness {
                    std::ops::ControlFlow::Break(evidence) => return Ok(evidence),
                    std::ops::ControlFlow::Continue(changed) => changed.await,
                }
            }
        })
        .await
        .map_err(|_| {
            ApiError::conflict("original native RUN observation is unavailable; no tests started")
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_original_typed_scope_refuses_even_without_registration_and_keeps_ordinary_available()
     {
        let state = crate::tests::test_app_state();
        let stamp = Uuid::new_v4();
        let stale = state
            .prepare_test_run_causal_admission(
                "session-probe",
                "test-old",
                None,
                Some(stamp),
                "C:/probe/old",
                None,
            )
            .await;
        assert!(matches!(stale, Err(error) if error.status == StatusCode::CONFLICT));
        let fresh = state
            .prepare_test_run_causal_admission(
                "session-probe",
                "test-new",
                None,
                None,
                "C:/probe/new",
                None,
            )
            .await;
        assert!(matches!(
            fresh,
            Ok(TestRunCausalAdmission::Api {
                selector: None,
                typed_stamp: None,
                ..
            })
        ));
    }
}
