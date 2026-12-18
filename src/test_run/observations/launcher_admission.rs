// Launcher matching for bound registration, extracted from observations.rs.
// Only determines which open invocations could overlap a plain worker.
// Observation custody, placement and verification stay with their owners.
use super::{LauncherOutputOwner, test_run_runtime_identity};
use crate::claude::EngramObservationProvenance;
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_focused_launcher,
    engram_has_absolute_launcher_script, engram_launcher_writer_worktree,
    engram_relative_launcher_writer_worktree,
};
use crate::engram::turn_checks::EngramHost;
use crate::engram::verification_record::engram_verification_record_row_matches;
use crate::state::StateInner;
use crate::test_run::{
    TestRunDisk, TestRunPreset, TestRunRegistration, plain_writer_root, test_run_path_key,
};
use crate::wire::ApiError;
use serde_json::Value;
use std::{collections::HashSet, path::Path, sync::Arc};

/// A possible location is only an admission constraint. A lost shell
/// cannot exclude any checkout, but each writer still affects just its own.
#[derive(Clone, Debug)]
pub(super) enum LauncherRoots {
    Known(Vec<String>),
    Anywhere,
}

impl LauncherRoots {
    pub(super) fn at(root: &Path) -> Self {
        Self::Known(vec![plain_writer_root(root)])
    }

    pub(super) fn includes(&self, root: &str) -> bool {
        match self {
            Self::Known(roots) => roots.iter().any(|candidate| candidate == root),
            Self::Anywhere => true,
        }
    }

    pub(super) fn live_overlaps(&self, inner: &StateInner, session: &str) -> HashSet<String> {
        match self {
            Self::Known(roots) => roots
                .iter()
                .filter(|root| inner.other_plain_writer(session, root).is_some())
                .cloned()
                .collect(),
            Self::Anywhere => inner
                .test_run_registrations
                .index()
                .pending_plain_runs()
                .filter_map(|run| inner.test_run_registrations.get(run))
                .filter(|row| row.initiating_session_id != session)
                .filter_map(|row| row.pending_plain_writer.root().cloned())
                .collect(),
        }
    }
}

/// Resolve original local locations off-lock. Node follows the script's
/// final link even when that spelling cannot establish artifact custody.
pub(super) fn possible_launcher_roots(
    command: &EngramCheckCommand,
    workdir: &Path,
    directories: Option<&[Option<String>]>,
) -> LauncherRoots {
    let Some(script) = command.argv.get(1).map(Path::new) else {
        return LauncherRoots::Anywhere;
    };
    if engram_has_absolute_launcher_script(command) {
        return engram_launcher_writer_worktree(script)
            .map_or(LauncherRoots::Anywhere, |path| LauncherRoots::at(&path));
    }
    if let Some(directory) = command.directory.as_deref() {
        return engram_relative_launcher_writer_worktree(workdir, Some(directory), script)
            .map_or(LauncherRoots::Anywhere, |path| LauncherRoots::at(&path));
    }
    let Some(directories) = directories else {
        return LauncherRoots::Anywhere;
    };
    let mut roots = Vec::new();
    for directory in directories {
        let Some(path) =
            engram_relative_launcher_writer_worktree(workdir, directory.as_deref(), script)
        else {
            return LauncherRoots::Anywhere;
        };
        let root = plain_writer_root(&path);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    LauncherRoots::Known(roots)
}

#[derive(Clone, Debug)]
pub(super) enum LauncherPlan {
    Full { detached: bool },
    Focused { detached: bool, argv: Arc<[String]> },
    Other,
}

impl LauncherPlan {
    pub(super) fn from_command(command: &EngramCheckCommand) -> Self {
        if !command.simple {
            return Self::Other;
        }
        if EngramHost::is_full_launcher(command) {
            // parseCommon uses the last explicit input selection. A plain
            // invocation cannot originate a committed registration.
            let input = command
                .argv
                .windows(2)
                .rev()
                .find(|pair| pair[0] == "--input");
            if input.is_some_and(|pair| pair[1] == "plain") {
                LauncherPlan::Other
            } else {
                LauncherPlan::Full {
                    detached: EngramHost::is_launch_only(command, EngramCommandExit::Code(0)),
                }
            }
        } else if let Some(Ok(launch)) =
            engram_focused_launcher(&command.program, &command.argv[1..])
            && launch.input != Some("plain")
        {
            LauncherPlan::Focused {
                detached: launch.detached,
                argv: launch.inner.into(),
            }
        } else {
            LauncherPlan::Other
        }
    }

    fn may_match(&self, disk: &TestRunDisk, request: &Value) -> bool {
        match self {
            LauncherPlan::Full { detached } => {
                disk.preset == TestRunPreset::Full && disk.detached == Some(*detached)
            }
            LauncherPlan::Focused { detached, argv } => {
                disk.preset == TestRunPreset::Focused
                    && disk.detached == Some(*detached)
                    && TestRunDisk::focused_request_matches(request, argv)
            }
            LauncherPlan::Other => false,
        }
    }
}

impl StateInner {
    pub(crate) fn launch_overlapped_plain_worker(
        &self,
        index: usize,
        registration: &TestRunRegistration,
        root: &str,
        disk: &TestRunDisk,
        request: &Value,
    ) -> Result<bool, ApiError> {
        let pending = &self.sessions[index].pending_launcher_outputs;
        if let Some(binding) = &registration.causal_binding {
            return Ok(pending
                .get(binding.execution_id())
                .is_some_and(|output| output.plain_overlap(root) == Some(true)));
        }
        if registration.declared_native.is_some() || request.get("scope").is_some() {
            return Ok(false);
        }
        // An explicit, validated RUN for this request takes precedence over
        // other executions of the same command. Never borrow a different RUN.
        let mut exact = 0;
        let mut exact_overlap = false;
        let mut possible = 0;
        let mut possible_overlap = false;
        let runtime = std::cell::LazyCell::new(|| {
            test_run_runtime_identity(&self.sessions[index], &EngramObservationProvenance::Ambient)
        });
        for (id, output) in pending {
            let Some(overlap) = output.plain_overlap(root) else {
                continue;
            };
            if let Some(row) = self.test_run_observations.get(id)
                && row.artifact.is_some()
            {
                if engram_verification_record_row_matches(row, registration) {
                    exact += 1;
                    exact_overlap |= overlap;
                }
            } else if output.owner == LauncherOutputOwner::CodexItem
                && let Some(artifact) = output.provisional_run.upgrade()
                && let Some(row) = self.test_run_observations.get(id)
                && row.summary.owner_session_id.as_ref()
                    == Some(&registration.initiating_session_id)
                && row.runtime_identity.is_some()
                && row.runtime_identity == *runtime
            {
                if artifact.run_id != registration.run_id {
                    continue;
                }
                if artifact.request_identity.as_ref() == Some(&registration.request_identity)
                    && test_run_path_key(&artifact.run_directory)
                        == test_run_path_key(&registration.run_directory)
                {
                    exact += 1;
                    exact_overlap |= overlap;
                } else {
                    possible += 1;
                    possible_overlap |= overlap;
                }
            } else if output.plan.may_match(disk, request) {
                possible += 1;
                possible_overlap |= overlap;
            }
        }
        if exact == 1 {
            return Ok(exact_overlap);
        }
        // A detached POST can beat the turn/start reply. A queued item
        // is only a possible origin, never proof of custody or credit.
        // Before off-lock resolution completes, the root is still unknown.
        let current_turn_generation = self.sessions[index].active_turn_generation;
        let mut provisional_overlap = false;
        for exposure in &self.test_runs.deferred_exposures {
            if !exposure.transferred
                && exposure.session == registration.initiating_session_id
                && let Some(start) = exposure.token.upgrade()
                && start
                    .roots
                    .get()
                    .is_none_or(|targets| targets.includes(root))
                && start.runtime_identity.is_some()
                && start.runtime_identity == *runtime
            {
                if let Some(plan) = start.plan.get() {
                    if plan.may_match(disk, request) {
                        possible += 1;
                        possible_overlap |= exposure.roots.contains(root);
                    }
                } else if exposure.roots.contains(root)
                    && start.provisional_plan_matches(current_turn_generation, |plan| {
                        plan.may_match(disk, request)
                    })
                {
                    provisional_overlap = true;
                }
            }
        }
        if (exact_overlap || possible_overlap) && exact + possible > 1 {
            return Err(ApiError::conflict(
                "ambiguous launcher identity. At least one matching launch overlapped a detached plain worker. Let the open launches finish and start a new check",
            ));
        }
        if exact == 0 && possible == 0 && provisional_overlap {
            return Ok(true);
        }
        Ok(possible_overlap)
    }
}
