// Engram's per-session MCP stdio descriptor for local agent runtimes.
//
// Owns descriptor selection, application or explicit removal of TermAl-owned
// environment on per-session agent processes, plus the base-tier context
// refresh lifecycle and its bounded `engram work next` child process.
// Runtime-specific JSON composition remains in `delegation_mcp/`; ordinary
// work-session transport and project settings validation remain in
// `engram/host_adapter/work_session.rs`.

use crate::delegation_mcp::{
    CODEX_TOOL_LAUNCH_ENV_NAMES, TERMAL_AGENT_PROCESS_ENV_NAMES,
    TERMAL_OWNED_AGENT_PROCESS_ENV_NAMES, TERMAL_SESSION_ROLE_ENV, TermalDelegationMcpStdioConfig,
};
use crate::engram::host_adapter::engram_host_command;
#[cfg(test)]
use crate::engram::host_adapter::engram_test_child_temp_env;
use crate::engram::host_adapter::{
    ENGRAM_CALL_WARNING_AFTER, ENGRAM_WORK_BINDING_COMMAND_TIMEOUT, EngramProcessTree,
    EngramProjectSettings, engram_actor_context, engram_project_for_session_locked,
    engram_runtime_actor_identity, engram_seat_id, join_engram_cli_output,
    spawn_engram_cli_output_reader, wait_engram_cli_command,
};
use crate::host::command::Command;
use crate::session::{RuntimeToken, SessionRuntime, kill_child_process};
use crate::state::{AppState, EngramMcpInstalledDescriptor, SessionRecord, StateInner};
use crate::terminal::configure_terminal_process_tree;
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{Agent, DelegationMode, DelegationStatus, DelegationWritePolicy, Project};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use shared_child::SharedChild;
use std::collections::BTreeMap;
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;
use std::{fs, io};

pub(crate) const ENGRAM_MCP_SERVER_NAME: &str = "engram";
pub(crate) const ENGRAM_HOME_ENV: &str = "ENGRAM_HOME";
pub(crate) const ENGRAM_ACTOR_ID_ENV: &str = "ENGRAM_ACTOR_ID";
pub(crate) const ENGRAM_ACTOR_CONTEXT_ENV: &str = "ENGRAM_ACTOR_CONTEXT";
pub(crate) const ENGRAM_SESSION_ID_ENV: &str = "ENGRAM_SESSION_ID";
pub(crate) const ENGRAM_AGENT_PROCESS_ENV_NAMES: [&str; 4] = [
    ENGRAM_HOME_ENV,
    ENGRAM_ACTOR_ID_ENV,
    ENGRAM_ACTOR_CONTEXT_ENV,
    ENGRAM_SESSION_ID_ENV,
];
pub(crate) const ENGRAM_REQUIRED_AGENT_PROCESS_ENV_NAMES: [&str; 3] =
    [ENGRAM_HOME_ENV, ENGRAM_ACTOR_ID_ENV, ENGRAM_SESSION_ID_ENV];
pub(crate) const ENGRAM_CONTEXT_NUDGE_MAX_BYTES: usize = 32 * 1024;
const ENGRAM_CONTEXT_NUDGE_READER_LABEL: &str = "context nudge";

/// The tracker's MCP tools that only read, each with the arguments it may
/// carry. By Engram's own account of its words these record nothing: no row,
/// no session or actor registration, no change of focus or delivery. A
/// read-only child needs them for the start-up recovery its project's
/// instructions require.
///
/// An argument that is not listed is refused, so one Engram adds later is not
/// admitted by default. `memories` takes no context generation here: with one
/// it records that the caller listed its memories. `next` only reads with
/// `peek: true` (checked in `engram_mcp_tool_call_only_reads`); without it, it
/// stages delivery and acknowledges the memory position. Every other word
/// writes.
pub(crate) const ENGRAM_MCP_READ_TOOLS: &[(&str, &[&str])] = &[
    ("next", &["peek", "limit", "verbose"]),
    (
        "ls",
        &[
            "after", "all", "blocked", "label", "limit", "mine", "optional", "ready", "required",
            "search", "under", "verbose",
        ],
    ),
    ("search", &["query", "limit"]),
    (
        "show",
        &[
            "work_ref",
            "after",
            "evaluation",
            "evaluations",
            "full",
            "gates",
            "history",
            "note",
            "notes",
        ],
    ),
    ("memories", &["after", "full", "query", "revision"]),
];

/// The tracker word in a server-qualified MCP tool name, when the name is one
/// of the tracker server's tools (`mcp__engram__<word>`). The qualified name
/// is the only identity a permission request carries; a bare leaf name never
/// matches, and neither does a server whose name merely starts the same way.
pub(crate) fn engram_mcp_tool_word(qualified_tool_name: &str) -> Option<&str> {
    qualified_tool_name
        .strip_prefix("mcp__")?
        .strip_prefix(ENGRAM_MCP_SERVER_NAME)?
        .strip_prefix("__")
        .filter(|word| !word.is_empty())
}

/// Whether one call of a tracker tool only reads: its word is on the list,
/// every argument it carries is listed for that word, and `next` peeks.
pub(crate) fn engram_mcp_tool_call_only_reads(word: &str, input: &Value) -> bool {
    let Some((_, allowed)) = ENGRAM_MCP_READ_TOOLS.iter().find(|(name, _)| *name == word) else {
        return false;
    };
    let peeks = match input {
        Value::Object(arguments) => {
            if arguments
                .keys()
                .any(|argument| !allowed.contains(&argument.as_str()))
            {
                return false;
            }
            arguments.get("peek") == Some(&Value::Bool(true))
        }
        // No arguments at all is the plain form of the word.
        Value::Null => false,
        _ => return false,
    };
    word != "next" || peeks
}

/// Whether the host lets a session's read-only gate admit tracker reads: the
/// session is the running child of a delegation that is not an evaluator, and
/// the host itself installed the tracker's server on its runtime. An evaluator
/// is briefed to call no tracker tool and gets none here.
pub(crate) fn read_only_child_tracker_reads_allowed_locked(
    inner: &StateInner,
    child_session_id: &str,
) -> bool {
    let Some(delegation_index) = inner.find_delegation_index_by_child_session_id(child_session_id)
    else {
        return false;
    };
    let delegation = &inner.delegations[delegation_index];
    delegation.child_session_id == child_session_id
        && delegation.mode != DelegationMode::Evaluator
        && delegation.status == DelegationStatus::Running
        && inner
            .find_session_index(child_session_id)
            .and_then(|index| inner.sessions.get(index))
            .is_some_and(|child| {
                child.engram_mcp_installed.is_some()
                    && child.session.parent_delegation_id.as_deref() == Some(delegation.id.as_str())
            })
}

pub(crate) struct EngramMcpRuntimeConfig {
    pub(crate) stdio: TermalDelegationMcpStdioConfig,
    pub(crate) installed: EngramMcpInstalledDescriptor,
}

/// Applies the base-tier identity to a per-session agent process.
///
/// Clear inherited values even when Engram is ineligible. The TermAl server may
/// itself have `ENGRAM_*` or parent-shell `CODEX_THREAD_ID`/`CODEX_TOOL_CALL_ID`
/// variables (for example when started from a Codex shell or during an operator
/// smoke test), which must not leak into spawned agent sessions.
pub(crate) fn apply_agent_process_env(
    command: &mut Command,
    termal: Option<&BTreeMap<String, String>>,
    engram: Option<&TermalDelegationMcpStdioConfig>,
) -> Result<()> {
    for name in TERMAL_OWNED_AGENT_PROCESS_ENV_NAMES
        .into_iter()
        .chain(CODEX_TOOL_LAUNCH_ENV_NAMES)
    {
        command.env_remove(name);
    }
    if let Some(termal) = termal {
        for name in TERMAL_AGENT_PROCESS_ENV_NAMES {
            let value = termal.get(name).with_context(|| {
                format!("TermAl session environment is missing required value `{name}`")
            })?;
            command.env(name, value);
        }
        if let Some(role) = termal.get(TERMAL_SESSION_ROLE_ENV) {
            command.env(TERMAL_SESSION_ROLE_ENV, role);
        }
    }
    for name in ENGRAM_AGENT_PROCESS_ENV_NAMES {
        command.env_remove(name);
    }
    let Some(engram) = engram else {
        return Ok(());
    };
    for name in ENGRAM_REQUIRED_AGENT_PROCESS_ENV_NAMES {
        let value = engram.env.get(name).with_context(|| {
            format!("Engram MCP descriptor is missing required agent environment `{name}`")
        })?;
        command.env(name, value);
    }
    if let Some(actor_context) = engram.env.get(ENGRAM_ACTOR_CONTEXT_ENV) {
        command.env(ENGRAM_ACTOR_CONTEXT_ENV, actor_context);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngramContextNudgePreparation {
    NotApplicable,
    Ready,
    Failed,
}

#[derive(Clone)]
pub(crate) struct EngramContextNudgeTarget {
    pub(crate) host_workdir: PathBuf,
    pub(crate) command: PathBuf,
    pub(crate) home: String,
    pub(crate) project_file: PathBuf,
    pub(crate) project_root: PathBuf,
    pub(crate) actor_id: String,
    pub(crate) actor_context: Option<String>,
    pub(crate) session_id: String,
    pub(crate) host_instance_id: String,
    pub(crate) generation: u64,
    /// False for a read-only delegation child. With a generation, the
    /// tracker's orientation tells the reader to list memories under it, a
    /// call a read-only child's gate refuses; without one it gives no such
    /// directive, and the child reads its memories with the plain listing,
    /// which a read-only Claude child's gate admits.
    pub(crate) advertise_context_generation: bool,
    pub(crate) timeout: Duration,
}

// Own the existing refresh reservation even if shutdown drops the worker
// before its closure runs, or the read fails before reaching publication.
pub(crate) struct EngramContextNudgeReadClaim {
    pub(crate) state: AppState,
    pub(crate) session_id: String,
    pub(crate) generation: u64,
    pub(crate) armed: std::sync::atomic::AtomicBool,
}

impl Drop for EngramContextNudgeReadClaim {
    fn drop(&mut self) {
        if !self.armed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        // This runs while the worker unwinds, and a second panic there aborts
        // the process. With the mutex poisoned, nothing can read the release.
        let Ok(mut inner) = self.state.inner.lock() else {
            return;
        };
        let Some(index) = inner.find_session_index(&self.session_id) else {
            return;
        };
        let cache = &mut inner.sessions[index].engram;
        if cache.context_nudge_in_progress_generation == Some(self.generation) {
            cache.context_nudge_in_progress = false;
            cache.context_nudge_in_progress_generation = None;
        }
    }
}

#[derive(PartialEq)]
struct ClaudeEngramProject {
    id: String,
    root: String,
    remote_id: String,
    settings: Option<EngramProjectSettings>,
    reset_generation: u64,
}

impl ClaudeEngramProject {
    fn capture(inner: &StateInner, project: &Project) -> Self {
        Self {
            id: project.id.clone(),
            root: project.root_path.clone(),
            remote_id: project.remote_id.clone(),
            settings: project.engram.clone(),
            reset_generation: inner.engram_project_resets.last_generation(&project.id),
        }
    }

    fn for_session(inner: &StateInner, session_id: &str) -> Option<Self> {
        engram_project_for_session_locked(inner, session_id)
            .map(|project| Self::capture(inner, project))
    }
}

pub(crate) struct ClaudeEngramLaunchCheck {
    project: Option<ClaudeEngramProject>,
    result: Result<bool>,
}

pub(crate) fn is_local_root_claude_locked(inner: &StateInner, index: usize) -> bool {
    let record = &inner.sessions[index];
    record.is_local_session()
        && record.session.agent == Agent::Claude
        && record.session.parent_delegation_id.is_none()
        && inner
            .find_delegation_index_by_child_session_id(&record.session.id)
            .is_none()
}

pub(crate) fn claude_runtime_needs_launch(record: &SessionRecord) -> bool {
    matches!(record.runtime, SessionRuntime::None) || record.runtime_reset_required
}

impl ClaudeEngramLaunchCheck {
    pub(crate) fn runtime_config(
        self,
        inner: &StateInner,
        session_id: &str,
    ) -> Result<Option<EngramMcpRuntimeConfig>> {
        if self.project != ClaudeEngramProject::for_session(inner, session_id) {
            bail!(
                "Engram project configuration changed before Claude could launch. Resume after the project settings settle"
            );
        }
        Ok(engram_mcp_runtime_config_with_declaration_locked(
            inner,
            session_id,
            Some(self.result?),
        ))
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_CLAUDE_BEFORE_DECLARATION_READ: std::cell::RefCell<Option<Box<dyn FnOnce(&FsPath)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, windows))]
thread_local! {
    pub(crate) static TEST_CLAUDE_BEFORE_ENGRAM_LAUNCH_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

fn check_claude_engram_declaration_readable(path: &FsPath) -> io::Result<()> {
    use std::io::Read;

    #[cfg(test)]
    if let Some(before_read) =
        TEST_CLAUDE_BEFORE_DECLARATION_READ.with(|slot| slot.borrow_mut().take())
    {
        before_read(path);
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A concurrent replacement with a FIFO must not block the open.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the declaration is no longer a regular file",
        ));
    }
    file.read_exact(&mut [0])
}

fn check_claude_engram_declaration(project_root: &FsPath) -> Result<bool> {
    let declaration = project_root.join(".engram-project");
    let result = match fs::metadata(&declaration) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {
            check_claude_engram_declaration_readable(&declaration).map(|()| true)
        }
        Ok(_) => Ok(false),
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && project_root.is_dir()
                && fs::symlink_metadata(&declaration)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    };
    result.with_context(|| {
        format!(
            "Engram eligibility is unavailable because TermAl could not inspect {}. Restore access to the project directory and its declaration, then Resume",
            declaration.display()
        )
    })
}

impl AppState {
    #[allow(dead_code)]
    pub(crate) fn engram_mcp_stdio_config_for_session(
        &self,
        session_id: &str,
    ) -> Option<TermalDelegationMcpStdioConfig> {
        self.refresh_engram_project_declaration_for_session_off_lock(session_id);
        let inner = self.inner.lock().expect("state mutex poisoned");
        engram_mcp_stdio_config_for_session_locked(&inner, session_id)
    }

    pub(crate) fn engram_mcp_stdio_config_for_runtime(
        &self,
        session_id: &str,
        runtime_token: &RuntimeToken,
    ) -> Option<TermalDelegationMcpStdioConfig> {
        self.refresh_engram_project_declaration_for_session_off_lock(session_id);
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let runtime_config = engram_mcp_runtime_config_for_session_locked(&inner, session_id)?;
        let index = inner.find_session_index(session_id)?;
        if !inner.sessions[index]
            .runtime
            .matches_runtime_token(runtime_token)
        {
            return None;
        }
        inner
            .session_mut_by_index(index)
            .expect("session index should be valid")
            .engram_mcp_installed = Some(runtime_config.installed);
        Some(runtime_config.stdio)
    }

    pub(crate) fn mark_engram_context_nudge_pending(&self, session_id: &str) {
        self.mark_engram_context_refresh_needed(session_id, None);
    }

    /// Compaction is a deferred refresh, not a configuration invalidation.
    /// Preparation retains fetched/in-flight pages until delivery acknowledges
    /// them. Missing ids (including legacy/Claude signals) cannot be deduped.
    pub(crate) fn mark_engram_context_refresh_needed(
        &self,
        session_id: &str,
        compaction_item_id: Option<&str>,
    ) -> bool {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let marked = record
            .engram
            .mark_context_refresh_needed(compaction_item_id);
        if marked {
            // Re-announce an active session role (or keep a pending live clear)
            // on the next turn after compaction.
            record.mark_session_role_compaction_refresh();
        }
        marked
    }

    /// Refreshes the repository-declaration cache without holding the global
    /// state mutex across the filesystem probe.
    pub(crate) fn refresh_engram_project_declaration_for_session_off_lock(
        &self,
        session_id: &str,
    ) -> bool {
        let snapshot = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return false;
            };
            if !inner.sessions[index].is_local_session() {
                inner.sessions[index].engram.context_nudge_pending = false;
                return false;
            }
            let Some(project) = engram_project_for_session_locked(&inner, session_id) else {
                inner.sessions[index].engram.context_nudge_pending = false;
                return false;
            };
            let project_id = project.id.clone();
            let project_root = project.root_path.clone();
            let settings = project.engram.clone();
            let base_enabled = project.remote_id == LOCAL_REMOTE_ID
                && settings
                    .as_ref()
                    .is_some_and(EngramProjectSettings::is_base_enabled);
            if !base_enabled {
                inner.engram_declared_project_ids.remove(&project_id);
                inner
                    .engram_declaration_checked_project_ids
                    .remove(&project_id);
                inner.sessions[index].engram.context_nudge_pending = false;
                return false;
            }
            if inner.engram_project_resets.contains(&project_id) {
                return inner.engram_declared_project_ids.contains(&project_id);
            }
            (project_id, project_root, settings)
        };
        let (project_id, project_root, settings) = snapshot;
        let project_file = PathBuf::from(&project_root).join(".engram-project");
        let declared = fs::metadata(&project_file)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let current =
            engram_project_for_session_locked(&inner, session_id).is_some_and(|project| {
                project.id == project_id
                    && project.root_path == project_root
                    && project.remote_id == LOCAL_REMOTE_ID
                    && project.engram == settings
                    && !inner.engram_project_resets.contains(&project_id)
            });
        if !current {
            return false;
        }
        let was_declared = inner.engram_declared_project_ids.contains(&project_id);
        let already_checked = !inner
            .engram_declaration_checked_project_ids
            .insert(project_id.clone());
        if declared {
            inner.engram_declared_project_ids.insert(project_id.clone());
        } else {
            inner.engram_declared_project_ids.remove(&project_id);
        }
        if already_checked && was_declared != declared {
            let affected = inner
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, record)| {
                    record.is_local_session()
                        && engram_project_for_session_locked(&inner, &record.session.id)
                            .is_some_and(|project| project.id == project_id)
                })
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            for index in affected {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                record.runtime_reset_required = true;
                record.engram.invalidate_context_nudge();
            }
        }
        declared
    }

    /// Reads the declaration for this explicit Claude launch without publishing
    /// the result to the shared project cache.
    pub(crate) fn prepare_engram_declaration_for_claude_launch_off_lock(
        &self,
        session_id: &str,
    ) -> Option<ClaudeEngramLaunchCheck> {
        #[cfg(all(test, windows))]
        if let Some(hook) =
            TEST_CLAUDE_BEFORE_ENGRAM_LAUNCH_CHECK.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        let (project, resetting) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner.find_session_index(session_id)?;
            if !is_local_root_claude_locked(&inner, index)
                || !claude_runtime_needs_launch(&inner.sessions[index])
            {
                return None;
            }
            let project = ClaudeEngramProject::for_session(&inner, session_id);
            let resetting = project
                .as_ref()
                .is_some_and(|project| inner.engram_project_resets.contains(&project.id));
            (project, resetting)
        };
        let result = match project.as_ref() {
            Some(project)
                if project.remote_id == LOCAL_REMOTE_ID
                    && project
                        .settings
                        .as_ref()
                        .is_some_and(EngramProjectSettings::is_base_enabled) =>
            {
                if resetting {
                    Err(anyhow!(
                        "Engram project settings are being changed. Resume after the project settings settle"
                    ))
                } else {
                    check_claude_engram_declaration(FsPath::new(&project.root))
                }
            }
            _ => Ok(false),
        };
        Some(ClaudeEngramLaunchCheck { project, result })
    }

    /// Ordinary sends only inspect local state and reserve an advisory read.
    /// Cached context remains available to prompt composition; an absent or
    /// in-flight page never holds provider enqueue.
    pub(crate) fn schedule_engram_context_nudge(&self, session_id: &str) {
        let generation = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            if !inner.sessions[index].is_local_session()
                || session_is_acceptance_evaluator_child_locked(&inner, session_id)
            {
                return;
            }
            let Some(project) = engram_project_for_session_locked(&inner, session_id) else {
                return;
            };
            if project.remote_id != LOCAL_REMOTE_ID
                || inner.engram_project_resets.contains(&project.id)
                || !project.engram.as_ref().is_some_and(|settings| {
                    settings.is_base_enabled()
                        && settings.binary_path.is_some()
                        && settings.home.is_some()
                })
            {
                return;
            }
            let cache = &mut inner.sessions[index].engram;
            if !cache.context_needs_refresh() || cache.context_nudge_in_progress {
                return;
            }
            let generation = if cache.context_refresh_needed {
                cache.context_nudge_generation.saturating_add(1)
            } else {
                cache.context_nudge_generation
            }
            .max(1);
            cache.context_nudge_generation = generation;
            cache.context_nudge_in_progress = true;
            cache.context_nudge_in_progress_generation = Some(generation);
            cache.context_refresh_needed = false;
            generation
        };
        let claim = Arc::new(EngramContextNudgeReadClaim {
            state: self.clone(),
            session_id: session_id.to_owned(),
            generation,
            armed: std::sync::atomic::AtomicBool::new(true),
        });
        // Retain a caller reference until spawn returns, so an OS spawn
        // failure cannot drop the claim while the capture registry is locked.
        let worker_claim = claim.clone();
        // The existing CLI read uses its own deadline and child cleanup;
        // it does not register that child for capture shutdown cancellation.
        if let Err(error) =
            self.capture_lifetime
                .spawn_observer("termal-context-nudge", move || {
                    let claim = worker_claim;
                    claim.state.prepare_engram_context_nudge_claiming_off_lock(
                        &claim.session_id,
                        None,
                        Some(&claim),
                    );
                })
        {
            eprintln!("engram> session={session_id} context refresh worker failed: {error}");
        }
    }

    /// Explicit synchronous preparation for context lifecycle fixtures. The
    /// production compact hook calls the same owner with its exact ticket.
    #[cfg(test)]
    pub(crate) fn prepare_engram_context_nudge_off_lock(
        &self,
        session_id: &str,
    ) -> EngramContextNudgePreparation {
        self.prepare_engram_context_nudge_claiming_off_lock(session_id, None, None)
    }

    /// The preparation above. With `compact_hook_generation`, it is a compact
    /// hook's own read: it starts only for the compaction's refresh request
    /// and claims exactly that generation, and it neither waits for another
    /// read nor reuses a page it did not fetch, nor reads again when the
    /// generation moved on meanwhile; each of those ends as `Failed`, and the
    /// next prompt carries the context instead.
    pub(crate) fn prepare_engram_context_nudge_claiming_off_lock(
        &self,
        session_id: &str,
        compact_hook_generation: Option<u64>,
        background_claim: Option<&EngramContextNudgeReadClaim>,
    ) -> EngramContextNudgePreparation {
        let background_generation = background_claim.map(|claim| claim.generation);
        let hook_read = compact_hook_generation.is_some();
        let mut project_declared =
            self.refresh_engram_project_declaration_for_session_off_lock(session_id);
        let wait_deadline = std::time::Instant::now()
            + ENGRAM_WORK_BINDING_COMMAND_TIMEOUT
            + Duration::from_secs(1);
        let mut waited_for_generation = None;
        loop {
            let target = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some(index) = inner.find_session_index(session_id) else {
                    return EngramContextNudgePreparation::NotApplicable;
                };
                let record = &inner.sessions[index];
                if !record.is_local_session() {
                    return EngramContextNudgePreparation::NotApplicable;
                }
                if background_generation.is_some_and(|expected| {
                    record.engram.context_nudge_generation != expected
                        || !record.engram.context_nudge_in_progress
                        || record.engram.context_nudge_in_progress_generation != Some(expected)
                }) {
                    return EngramContextNudgePreparation::Failed;
                }
                // An evaluator has no tracker server and is briefed by the
                // host alone; an orientation of its own would only point it
                // at tracker calls it cannot make.
                if session_is_acceptance_evaluator_child_locked(&inner, session_id) {
                    return EngramContextNudgePreparation::NotApplicable;
                }
                // Reuse the pending orientation snapshot until runtime admission.
                // This is only a local prompt cache: peek neither stages nor
                // acknowledges an Engram delivery page, including on refresh.
                if hook_read
                    && (record.engram.pending_context_nudge.is_some()
                        || !record.engram.context_nudge_pending
                        || record.engram.context_nudge_in_progress
                        || !record.engram.context_refresh_needed)
                {
                    return EngramContextNudgePreparation::Failed;
                }
                if record.engram.pending_context_nudge.is_some() {
                    return EngramContextNudgePreparation::Ready;
                }
                if !record.engram.context_nudge_pending {
                    return EngramContextNudgePreparation::Ready;
                }
                if record.engram.context_nudge_in_progress && background_generation.is_none() {
                    waited_for_generation = record.engram.context_nudge_in_progress_generation;
                    None
                } else {
                    if waited_for_generation == Some(record.engram.context_nudge_generation) {
                        return EngramContextNudgePreparation::Failed;
                    }
                    let Some(project) = engram_project_for_session_locked(&inner, session_id)
                    else {
                        return EngramContextNudgePreparation::NotApplicable;
                    };
                    let Some(settings) = project.engram.as_ref() else {
                        return EngramContextNudgePreparation::NotApplicable;
                    };
                    if project.remote_id != LOCAL_REMOTE_ID
                        || inner.engram_project_resets.contains(&project.id)
                        || !settings.is_base_enabled()
                    {
                        return EngramContextNudgePreparation::NotApplicable;
                    }
                    let (Some(command), Some(home)) =
                        (settings.binary_path.as_deref(), settings.home.as_deref())
                    else {
                        return EngramContextNudgePreparation::NotApplicable;
                    };
                    let generation = background_generation.unwrap_or_else(|| {
                        if record.engram.context_refresh_needed {
                            record.engram.context_nudge_generation.saturating_add(1)
                        } else {
                            record.engram.context_nudge_generation
                        }
                        .max(1)
                    });
                    if compact_hook_generation.is_some_and(|expected| expected != generation) {
                        return EngramContextNudgePreparation::Failed;
                    }
                    let (actor_id, actor_context) = engram_runtime_actor_identity(
                        &inner.preferences.engram.developer_name,
                        record,
                    );
                    let project_root = PathBuf::from(&project.root_path);
                    let project_file = project_root.join(".engram-project");
                    if !project_declared {
                        return EngramContextNudgePreparation::NotApplicable;
                    }
                    let advertise_context_generation =
                        !session_is_read_only_delegation_child_locked(&inner, session_id);
                    let target = EngramContextNudgeTarget {
                        host_workdir: inner.engram_host_adapter.host_workdir.clone(),
                        command: PathBuf::from(command),
                        home: home.to_owned(),
                        project_file,
                        project_root,
                        actor_id,
                        actor_context,
                        session_id: session_id.to_owned(),
                        host_instance_id: self.server_instance_id.clone(),
                        generation,
                        advertise_context_generation,
                        timeout: ENGRAM_WORK_BINDING_COMMAND_TIMEOUT,
                    };
                    let record = inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid");
                    record.engram.context_nudge_in_progress = true;
                    record.engram.context_nudge_in_progress_generation = Some(generation);
                    record.engram.context_nudge_generation = generation;
                    // A later boundary during this read sets this back to true;
                    // completing this read must not consume that later request.
                    if background_generation.is_none() {
                        record.engram.context_refresh_needed = false;
                    }
                    Some(target)
                }
            };

            let Some(target) = target else {
                if std::time::Instant::now() >= wait_deadline {
                    eprintln!(
                        "engram> session={session_id} timed out waiting for context refresh ownership"
                    );
                    return EngramContextNudgePreparation::Failed;
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };

            let result = run_engram_context_nudge(&target);
            project_declared =
                self.refresh_engram_project_declaration_for_session_off_lock(session_id);
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return EngramContextNudgePreparation::NotApplicable;
            };
            let target_still_current = engram_project_for_session_locked(&inner, session_id)
                .filter(|project| {
                    project.remote_id == LOCAL_REMOTE_ID
                        && !inner.engram_project_resets.contains(&project.id)
                })
                .and_then(|project| project.engram.as_ref().map(|settings| (project, settings)))
                .is_some_and(|(project, settings)| {
                    settings.is_base_enabled()
                        && PathBuf::from(&project.root_path) == target.project_root
                        && settings.binary_path.as_deref()
                            == Some(target.command.to_string_lossy().as_ref())
                        && settings.home.as_deref() == Some(target.home.as_str())
                        && inner
                            .find_session_index(session_id)
                            .and_then(|index| inner.sessions.get(index))
                            .is_some_and(|record| {
                                engram_runtime_actor_identity(
                                    &inner.preferences.engram.developer_name,
                                    record,
                                ) == (target.actor_id.clone(), target.actor_context.clone())
                            })
                        && project_declared
                });
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            if record.engram.context_nudge_in_progress_generation == Some(target.generation) {
                // Release and disarm together: a retry may reserve this same
                // context generation as soon as StateInner is unlocked.
                if let Some(claim) = background_claim {
                    claim
                        .armed
                        .store(false, std::sync::atomic::Ordering::Release);
                }
                record.engram.context_nudge_in_progress = false;
                record.engram.context_nudge_in_progress_generation = None;
            }
            if record.engram.context_nudge_generation != target.generation {
                if hook_read || background_generation.is_some() {
                    // Superseded while read: a newer read is the next
                    // prompt's, never this hook's answer.
                    return EngramContextNudgePreparation::Failed;
                }
                drop(inner);
                continue;
            }
            if !target_still_current {
                // An active runtime may change its reported actor identity
                // without invalidating the context generation. Leave an
                // advisory request pending for the current identity instead.
                if background_generation.is_some() {
                    return EngramContextNudgePreparation::Failed;
                }
                record.engram.context_nudge_pending = false;
                record.engram.pending_context_nudge = None;
                return EngramContextNudgePreparation::NotApplicable;
            }
            match result {
                Ok(context) => {
                    record.engram.pending_context_nudge = (!context.is_empty()).then_some(context);
                    record.engram.context_nudge_pending = record.engram.context_refresh_needed
                        && record.engram.pending_context_nudge.is_none();
                    return EngramContextNudgePreparation::Ready;
                }
                Err(error) => {
                    eprintln!(
                        "engram> session={} context nudge failed: {error}",
                        target.session_id
                    );
                    return EngramContextNudgePreparation::Failed;
                }
            }
        }
    }

    // Acknowledges local runtime-channel acceptance, not Engram work delivery.
    pub(crate) fn acknowledge_engram_context_nudge_delivery(
        &self,
        session_id: &str,
        active_turn_generation: u64,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        if record.engram.context_nudge_delivery_turn_generation != Some(active_turn_generation) {
            return;
        }
        if record.engram.context_nudge_delivery_generation
            == Some(record.engram.context_nudge_generation)
        {
            record.engram.pending_context_nudge = None;
            record.engram.context_nudge_pending |= record.engram.context_refresh_needed;
        }
        record.engram.context_nudge_delivery_generation = None;
        record.engram.context_nudge_delivery_turn_generation = None;
    }

    /// A compaction's SessionStart hook callback arrived: records its request
    /// for a fresh context and returns what the callback's answer is
    /// correlated with: the generation the compaction's own read claims and
    /// the session's Engram settings identity now. `None` when the session
    /// has no Engram context to give; the request stays recorded, so the next
    /// prompt still asks.
    pub(crate) fn begin_engram_compact_hook_read(
        &self,
        session_id: &str,
    ) -> Option<EngramCompactHookTicket> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session_id)?;
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        record.engram.mark_context_refresh_needed(None);
        record.mark_session_role_compaction_refresh();
        let identity = engram_compact_hook_identity_locked(&inner, session_id)?;
        let engram = &inner.sessions[index].engram;
        let generation = if engram.context_refresh_needed {
            engram.context_nudge_generation.saturating_add(1)
        } else {
            engram.context_nudge_generation
        }
        .max(1);
        Some(EngramCompactHookTicket {
            generation,
            identity,
        })
    }

    /// The work context a compaction's SessionStart hook answers with: the
    /// page the hook's own read fetched for `ticket`, or `None` when there is
    /// none to give (not applicable, a failed read, another read under way, a
    /// generation that moved on, or a settings change meanwhile). The
    /// compaction already asked for a fresh context: a page fetched before it
    /// and not yet sent is a superseded local peek, dropped so the answer is
    /// never an older page under the compaction's new generation. A page a
    /// prompt is carrying right now stays, and the hook answers without it.
    pub(crate) fn prepare_engram_compact_hook_context_off_lock(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        ticket: &EngramCompactHookTicket,
    ) -> Option<String> {
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner.find_session_index(session_id)?;
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            if record.engram.context_nudge_delivery_generation.is_some() {
                return None;
            }
            if record.engram.context_refresh_needed {
                record.engram.pending_context_nudge = None;
            }
        }
        if self.prepare_engram_context_nudge_claiming_off_lock(
            session_id,
            Some(ticket.generation),
            None,
        ) != EngramContextNudgePreparation::Ready
        {
            return None;
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session_id)?;
        if inner.sessions[index].engram.context_refresh_needed {
            // Another compaction asked again while this one was read.
            return None;
        }
        if !compact_hook_page_is_current(&inner, index, token, ticket) {
            return None;
        }
        inner.sessions[index].engram.pending_context_nudge.clone()
    }

    /// The compact hook's answer for `ticket` was written to runtime `token`:
    /// that page is delivered, so the next prompt does not carry it again.
    /// Nothing changes when the runtime is no longer the session's, the
    /// generation moved on (a newer compaction or a settings change), the
    /// settings identity changed, or a prompt carrying the page is in flight.
    /// A later compaction's request for a fresh context stays.
    pub(crate) fn acknowledge_engram_compact_hook_delivery(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        ticket: &EngramCompactHookTicket,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        if !compact_hook_page_is_current(&inner, index, token, ticket) {
            return;
        }
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        record.engram.pending_context_nudge = None;
        record.engram.context_nudge_pending = record.engram.context_refresh_needed;
    }

    /// Whether the page for `ticket` may still be written to runtime `token`
    /// as the compact hook's answer: the conditions under which its written
    /// answer is acknowledged.
    pub(crate) fn engram_compact_hook_context_is_current(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        ticket: &EngramCompactHookTicket,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .is_some_and(|index| compact_hook_page_is_current(&inner, index, token, ticket))
    }
}

/// What a compact hook callback's answer is correlated with, taken when the
/// callback arrives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramCompactHookTicket {
    /// The generation the compaction's own context read claims.
    pub(crate) generation: u64,
    pub(crate) identity: EngramCompactHookIdentity,
}

/// The Engram settings a session's context is read under: its project, the
/// project's settings, and the actor the read speaks for. A disable, a reset,
/// a project change or any settings change makes it differ.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct EngramCompactHookIdentity {
    pub(crate) project_id: String,
    pub(crate) root_path: String,
    pub(crate) settings: EngramProjectSettings,
    pub(crate) actor: (String, Option<String>),
}

impl std::fmt::Debug for EngramCompactHookIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EngramCompactHookIdentity")
            .field("project_id", &self.project_id)
            .field("root_path", &self.root_path)
            .field("actor", &self.actor)
            .finish_non_exhaustive()
    }
}

/// The session's Engram settings identity, or `None` when its context is
/// not read at all: no local project, a reset under way, or Engram disabled.
fn engram_compact_hook_identity_locked(
    inner: &StateInner,
    session_id: &str,
) -> Option<EngramCompactHookIdentity> {
    let project = engram_project_for_session_locked(inner, session_id)?;
    let settings = project.engram.as_ref()?;
    if project.remote_id != LOCAL_REMOTE_ID
        || inner.engram_project_resets.contains(&project.id)
        || !settings.is_base_enabled()
    {
        return None;
    }
    let record = &inner.sessions[inner.find_session_index(session_id)?];
    Some(EngramCompactHookIdentity {
        project_id: project.id.clone(),
        root_path: project.root_path.clone(),
        settings: settings.clone(),
        actor: engram_runtime_actor_identity(&inner.preferences.engram.developer_name, record),
    })
}

/// The compact hook's page for `ticket` is still the session's undelivered
/// page for runtime `token`: no newer compaction or settings change moved the
/// generation on, the settings identity is the one the callback met, and no
/// prompt carrying it is in flight.
fn compact_hook_page_is_current(
    inner: &StateInner,
    index: usize,
    token: &RuntimeToken,
    ticket: &EngramCompactHookTicket,
) -> bool {
    let record = &inner.sessions[index];
    record.runtime.matches_runtime_token(token)
        && record.engram.context_nudge_generation == ticket.generation
        && record.engram.pending_context_nudge.is_some()
        && record.engram.context_nudge_delivery_generation.is_none()
        && engram_compact_hook_identity_locked(inner, &record.session.id).as_ref()
            == Some(&ticket.identity)
}

/// The host fence around an Engram work context, as a prompt or a hook's
/// additional context carries it.
pub(crate) fn engram_context_fence(context: &str) -> String {
    // The context comes from an external CLI/store. Keep it inside the host
    // fence even if a work item contains the literal closing delimiter.
    let context = context.replace('<', "&lt;");
    format!("<engram-work-context>\n{context}\n</engram-work-context>")
}

#[cfg(test)]
pub(crate) type TestEngramContextRead =
    Box<dyn FnOnce() -> std::result::Result<String, String> + Send>;

#[cfg(test)]
pub(crate) fn engram_test_context_reads() -> &'static Mutex<BTreeMap<PathBuf, TestEngramContextRead>>
{
    static READS: std::sync::OnceLock<Mutex<BTreeMap<PathBuf, TestEngramContextRead>>> =
        std::sync::OnceLock::new();
    READS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub(crate) fn run_engram_context_nudge(
    target: &EngramContextNudgeTarget,
) -> std::result::Result<String, String> {
    let started = std::time::Instant::now();
    #[cfg(test)]
    {
        let read = engram_test_context_reads()
            .lock()
            .unwrap()
            .remove(&target.project_root);
        if let Some(read) = read {
            return read();
        }
    }
    // A fresh host UUID prevents reuse after restore or a crash before persistence.
    // Keep the existing counter for context boundaries within this host run.
    let context_generation = format!("termal-{}-{}", target.host_instance_id, target.generation);
    let mut command = engram_host_command(
        &target.command,
        &target.project_root,
        &target.project_file,
        FsPath::new(&target.home),
        &target.host_workdir,
    )
    .map_err(|error| error.message)?;
    configure_terminal_process_tree(&mut command);
    // Test-only: the child's temporary files stay in its Engram home
    // (src/engram/host_adapter/test_child_temp.rs).
    #[cfg(test)]
    for (name, value) in engram_test_child_temp_env(FsPath::new(&target.home)) {
        command.env(name, value);
    }
    command
        .arg("--project-file")
        .arg(&target.project_file)
        .arg("--home")
        .arg(&target.home)
        .arg("work")
        .arg("--actor-id")
        .arg(&target.actor_id)
        .arg("--session-id")
        .arg(&target.session_id);
    if let Some(actor_context) = target.actor_context.as_deref() {
        command.arg("--actor-context").arg(actor_context);
    }
    // Startup and post-compaction context are advisory and may be
    // truncated or never sent. Only the agent's ordinary next advances.
    // Generation informs the read-only memories.changed signal. Peek
    // neither persists nor acknowledges that memory advertisement.
    command.arg("next").arg("--peek");
    if target.advertise_context_generation {
        command.arg("--context-generation").arg(context_generation);
    }
    command
        .env(ENGRAM_HOME_ENV, &target.home)
        .env(ENGRAM_ACTOR_ID_ENV, &target.actor_id)
        .env(ENGRAM_SESSION_ID_ENV, &target.session_id);
    if let Some(actor_context) = target.actor_context.as_deref() {
        command.env(ENGRAM_ACTOR_CONTEXT_ENV, actor_context);
    } else {
        command.env_remove(ENGRAM_ACTOR_CONTEXT_ENV);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start `engram work next`: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "`engram work next` stdout is unavailable".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "`engram work next` stderr is unavailable".to_owned())?;
    let process = Arc::new(
        SharedChild::new(child)
            .map_err(|error| format!("failed sharing `engram work next`: {error}"))?,
    );
    let process_tree = EngramProcessTree::attach(&process).map_err(|error| {
        let _ = kill_child_process(&process, "Engram context nudge");
        let _ = process.wait();
        format!("failed preparing `engram work next` process tree: {error:#}")
    })?;
    process_tree
        .resume_after_attach(&process)
        .map_err(|error| {
            let _ = process_tree.terminate(&process);
            let _ = process.wait();
            format!("failed resuming `engram work next`: {error:#}")
        })?;
    let stdout_reader = spawn_engram_cli_output_reader(stdout, ENGRAM_CONTEXT_NUDGE_READER_LABEL);
    let stderr_reader = spawn_engram_cli_output_reader(stderr, ENGRAM_CONTEXT_NUDGE_READER_LABEL);
    let timeout = target.timeout;
    let status = wait_engram_cli_command(
        || process.try_wait(),
        || started.elapsed(),
        || std::thread::sleep(Duration::from_millis(5)),
        timeout,
        ENGRAM_CALL_WARNING_AFTER,
        "work next",
        |elapsed| {
            eprintln!(
                "engram warning> work next still running after {} ms",
                elapsed.as_millis()
            )
        },
    )
    .map_err(|error| error.message);
    if status.is_err() {
        let _ = process_tree.terminate(&process);
        let _ = process.wait();
    }
    let stdout = join_engram_cli_output(stdout_reader, ENGRAM_CONTEXT_NUDGE_READER_LABEL, "stdout")
        .map_err(|error| error.message)?;
    let stderr = join_engram_cli_output(stderr_reader, ENGRAM_CONTEXT_NUDGE_READER_LABEL, "stderr")
        .map_err(|error| error.message)?;
    let status = status?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("`engram work next` exited with {status}")
        } else {
            format!("`engram work next` failed: {stderr}")
        });
    }
    let mut value = String::from_utf8(stdout)
        .map_err(|error| format!("`engram work next` returned non-UTF-8 text: {error}"))?;
    if truncate_engram_context_nudge(&mut value) {
        eprintln!(
            "engram> session={} truncated work context to {} bytes",
            target.session_id, ENGRAM_CONTEXT_NUDGE_MAX_BYTES
        );
    }
    Ok(value.trim().to_owned())
}

pub(crate) fn truncate_engram_context_nudge(value: &mut String) -> bool {
    if value.len() <= ENGRAM_CONTEXT_NUDGE_MAX_BYTES {
        return false;
    }
    let mut boundary = ENGRAM_CONTEXT_NUDGE_MAX_BYTES;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value.truncate(boundary);
    true
}

#[allow(dead_code)]
pub(crate) fn engram_mcp_stdio_config_for_session_locked(
    inner: &StateInner,
    session_id: &str,
) -> Option<TermalDelegationMcpStdioConfig> {
    engram_mcp_runtime_config_for_session_locked(inner, session_id).map(|config| config.stdio)
}

/// Whether `session_id` is the child of an acceptance-evaluation delegation.
/// An evaluator is briefed from the tracker by the host and records its
/// verdicts through the host's submission tool, so it is given no tracker
/// server of its own: a tracker call it makes is absent by construction, not
/// refused by an instruction in its brief.
pub(crate) fn session_is_acceptance_evaluator_child_locked(
    inner: &StateInner,
    session_id: &str,
) -> bool {
    inner
        .find_delegation_index_by_child_session_id(session_id)
        .map(|index| &inner.delegations[index])
        .is_some_and(|delegation| {
            delegation.child_session_id == session_id
                && delegation.mode == DelegationMode::Evaluator
        })
}

/// Whether `session_id` is the child of a read-only delegation, whatever the
/// delegation's status: a follow-up turn to a finished read-only delegation is
/// dispatched before the delegation is marked running again, and is still
/// read-only. A child whose delegation record is missing counts as read-only.
pub(crate) fn session_is_read_only_delegation_child_locked(
    inner: &StateInner,
    session_id: &str,
) -> bool {
    let Some(delegation_id) = inner
        .find_session_index(session_id)
        .and_then(|index| inner.sessions.get(index))
        .and_then(|record| record.session.parent_delegation_id.as_deref())
    else {
        return false;
    };
    inner
        .delegations
        .iter()
        .find(|delegation| delegation.id == delegation_id)
        .is_none_or(|delegation| delegation.write_policy == DelegationWritePolicy::ReadOnly)
}

pub(crate) fn engram_mcp_runtime_config_for_session_locked(
    inner: &StateInner,
    session_id: &str,
) -> Option<EngramMcpRuntimeConfig> {
    engram_mcp_runtime_config_with_declaration_locked(inner, session_id, None)
}

fn engram_mcp_runtime_config_with_declaration_locked(
    inner: &StateInner,
    session_id: &str,
    declared: Option<bool>,
) -> Option<EngramMcpRuntimeConfig> {
    let session = inner
        .find_session_index(session_id)
        .and_then(|index| inner.sessions.get(index))?;
    if !session.is_local_session() {
        return None;
    }
    if session_is_acceptance_evaluator_child_locked(inner, session_id) {
        return None;
    }
    let project = engram_project_for_session_locked(inner, session_id)?;
    if project.remote_id != LOCAL_REMOTE_ID || inner.engram_project_resets.contains(&project.id) {
        return None;
    }
    let settings = project.engram.as_ref()?;
    if !settings.is_base_enabled() {
        return None;
    }
    let command = settings.binary_path.as_deref()?.to_owned();
    let home = settings.home.as_deref()?;
    if !declared.unwrap_or_else(|| inner.engram_declared_project_ids.contains(&project.id)) {
        return None;
    }
    let project_file = PathBuf::from(&project.root_path).join(".engram-project");
    let actor_id = engram_seat_id(&inner.preferences.engram.developer_name, &session.session);
    let actor_context = engram_actor_context(&session.session);
    let mut args = vec![
        "--project-file".to_owned(),
        project_file.to_string_lossy().into_owned(),
        "--home".to_owned(),
        home.to_owned(),
        "mcp".to_owned(),
        "--actor-id".to_owned(),
        actor_id.clone(),
    ];
    if let Some(actor_context) = actor_context.as_ref() {
        args.extend(["--actor-context".to_owned(), actor_context.clone()]);
    }
    args.extend(["--session-id".to_owned(), session_id.to_owned()]);
    let mut env = BTreeMap::new();
    env.insert(ENGRAM_HOME_ENV.to_owned(), home.to_owned());
    env.insert(ENGRAM_ACTOR_ID_ENV.to_owned(), actor_id.clone());
    if let Some(actor_context) = actor_context.as_ref() {
        env.insert(ENGRAM_ACTOR_CONTEXT_ENV.to_owned(), actor_context.clone());
    }
    env.insert(ENGRAM_SESSION_ID_ENV.to_owned(), session_id.to_owned());
    let installed = EngramMcpInstalledDescriptor {
        binary_path: command.clone(),
        home: home.to_owned(),
        actor_id,
        actor_context,
        store_key: settings.authority_store_key.clone(),
    };
    Some(EngramMcpRuntimeConfig {
        stdio: TermalDelegationMcpStdioConfig { command, args, env },
        installed,
    })
}
