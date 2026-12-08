// Giving a session its Codex runtime: the handle that attaches it to its
// profile's shared app-server or gives a delegation child a server of its
// own, launching a shared, owned or account app-server, the profile's
// Codex home, and the app-server command with its environment. Under
// test, the registry of fixture producers that stand in for the Codex
// executable. Does not own the process and its threads
// (runtime_process.rs). New file, split from codex.rs.

use crate::codex::account::CodexAccountWire;
use crate::codex::bin::codex_command;
#[cfg(test)]
use crate::codex::home::prepare_codex_home_from;
use crate::codex::home::{
    CodexHomeAuth, prepare_codex_home, resolve_termal_codex_home, validate_managed_codex_home_path,
};
use crate::codex::runtime_process::start_codex_runtime_process;
use crate::engram_mcp_config::apply_agent_process_env;
use crate::host_command::Command;
use crate::owned_codex_server::{CodexServerOwnership, OwnedCodexServerLaunch};
use crate::session_runtime::{CodexRuntimeHandle, SharedCodexRuntime, SharedCodexSessionHandle};
use crate::shared_codex_profile::{SharedCodexProfile, shared_codex_read_only_sandbox_path};
use crate::state::AppState;
use anyhow::{Result, anyhow, bail};
#[cfg(test)]
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
#[cfg(test)]
use std::sync::{Arc, LazyLock, Mutex};

/// Spawns Codex runtime on its profile's shared app-server. Only tests use
/// this shorthand; production callers choose an ownership.
#[cfg(test)]
pub(crate) fn spawn_codex_runtime(
    state: AppState,
    session_id: String,
    workdir: String,
    profile: SharedCodexProfile,
) -> Result<CodexRuntimeHandle> {
    spawn_codex_runtime_owned_by(
        state,
        session_id,
        workdir,
        profile,
        CodexServerOwnership::Shared,
    )
}

/// Whether a delegation child gets an app-server of its own. Under test, only
/// a registered fixture may stand in for Codex: a test without one keeps its
/// delegation children on the wire it installed and never launches the real
/// executable or seeds a Codex home from the user's.
fn launches_owned_codex_servers(state: &AppState) -> bool {
    #[cfg(test)]
    if test_codex_app_server_fixture(&state.default_workdir).is_none() {
        return false;
    }
    state.agent_runtime_spawning_enabled
}

/// Spawns the Codex runtime of a session. A delegation child gets an
/// app-server of its own, whose process tree ends with the child's last
/// runtime handle; every other session attaches to its profile's shared
/// app-server.
pub(crate) fn spawn_codex_runtime_owned_by(
    state: AppState,
    session_id: String,
    _workdir: String,
    profile: SharedCodexProfile,
    ownership: CodexServerOwnership,
) -> Result<CodexRuntimeHandle> {
    let shared_runtime = match ownership {
        CodexServerOwnership::Delegation if launches_owned_codex_servers(&state) => {
            spawn_shared_codex_runtime(state.clone(), profile, ownership)?
        }
        // Otherwise the session attaches to its profile's shared slot.
        _ => state.shared_codex_runtime_for(profile)?,
    };
    let shared_session = SharedCodexSessionHandle {
        runtime: shared_runtime.clone(),
        session_id,
    };
    // Shared-session state is inserted lazily once Codex starts or resumes a real thread.
    // Avoiding eager registration here keeps the first-turn dispatch path from taking the
    // shared-session mutex while `state.inner` is still locked.

    Ok(CodexRuntimeHandle {
        runtime_id: shared_runtime.runtime_id.clone(),
        input_tx: shared_runtime.input_tx.clone(),
        process: shared_runtime.process.clone(),
        shared_session: Some(shared_session),
    })
}

/// Test-only app-server producers, keyed by the owning `AppState`'s default
/// workdir so concurrent tests never see each other's fixture. A state with
/// no entry launches exactly as production does.
#[cfg(test)]
pub(crate) type TestCodexAppServerFixture = Arc<dyn Fn() -> Command + Send + Sync>;

#[cfg(test)]
pub(crate) static TEST_CODEX_APP_SERVER_FIXTURES: LazyLock<
    Mutex<HashMap<String, TestCodexAppServerFixture>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// No test build ever launches the real Codex executable; kept as a call so
/// the production launch below stays compiled and checked in test builds.
#[cfg(test)]
fn test_launches_real_codex() -> bool {
    false
}

#[cfg(test)]
fn test_codex_app_server_fixture(default_workdir: &str) -> Option<TestCodexAppServerFixture> {
    TEST_CODEX_APP_SERVER_FIXTURES
        .lock()
        .expect("Codex app-server fixture registry poisoned")
        .get(default_workdir)
        .cloned()
}

/// Starts a Codex app-server for `profile`. A `Shared` server serves every
/// root session of the profile from its slot; a `Delegation` server serves
/// one delegation child and owns its whole process tree, which ends when the
/// last handle to it drops.
pub(crate) fn spawn_shared_codex_runtime(
    state: AppState,
    profile: SharedCodexProfile,
    ownership: CodexServerOwnership,
) -> Result<SharedCodexRuntime> {
    if !state.agent_runtime_spawning_enabled {
        bail!("agent runtime spawning is disabled for this AppState");
    }
    let _admission = if ownership == CodexServerOwnership::Delegation {
        // Before the launch: a server must never exist that nothing can end.
        let admission = state.codex_account.admit_launch()?;
        state.owned_codex_servers.ensure_cleanup_worker()?;
        Some(admission)
    } else {
        None
    };
    let (codex_home, mut command) = codex_app_server_command(&state, profile, ownership, false)?;
    let owned_launch = match ownership {
        CodexServerOwnership::Delegation => Some((
            profile,
            OwnedCodexServerLaunch::prepare(&state, &mut command)?,
        )),
        CodexServerOwnership::Shared => None,
    };
    start_shared_codex_runtime(state, codex_home, &mut command, owned_launch)
}

pub(crate) fn codex_profile_home(state: &AppState, profile: SharedCodexProfile) -> PathBuf {
    #[cfg(test)]
    if !test_launches_real_codex() {
        return PathBuf::from(&state.default_workdir)
            .join("fixture-codex-home")
            .join(profile.codex_home_scope());
    }
    resolve_termal_codex_home(&state.default_workdir, profile.codex_home_scope())
}

pub(crate) fn spawn_codex_account_runtime(
    state: &AppState,
    profile: SharedCodexProfile,
    wire: CodexAccountWire,
) -> Result<SharedCodexRuntime> {
    if !state.agent_runtime_spawning_enabled {
        bail!("agent runtime spawning is disabled for this AppState");
    }
    let (home, mut command) =
        codex_app_server_command(state, profile, CodexServerOwnership::Shared, true)?;
    start_codex_runtime_process(state.clone(), home, &mut command, None, Some(wire))
}

fn codex_app_server_command(
    state: &AppState,
    profile: SharedCodexProfile,
    ownership: CodexServerOwnership,
    account_operation: bool,
) -> Result<(PathBuf, Command)> {
    let auth = match (state.codex_account.uses_standalone(), account_operation) {
        (true, false) => CodexHomeAuth::Standalone,
        (true, true) => CodexHomeAuth::Enrollment,
        (false, _) => CodexHomeAuth::Managed,
    };
    // Under test only a registered disposable protocol producer is launched:
    // it replaces executable discovery and the user Codex home, while launch,
    // containment and the wire stay production. A test never starts the real
    // provider or copies the user's credentials.
    #[cfg(test)]
    if !test_launches_real_codex() {
        let Some(fixture) = test_codex_app_server_fixture(&state.default_workdir) else {
            bail!("a test launches a Codex app-server only through a registered fixture");
        };
        let codex_home = codex_profile_home(state, profile);
        let source = state.codex_account.fixture_standalone_home();
        let codex_home = state
            .owned_codex_servers
            .prepared_home(profile, ownership, || {
                prepare_codex_home_from(source.as_deref(), &codex_home, auth)?;
                Ok(codex_home)
            })?;
        if auth == CodexHomeAuth::Managed {
            validate_managed_codex_home_path(&codex_home).map_err(|error| anyhow!(error))?;
        }
        let mut command = fixture();
        command
            .env("CODEX_HOME", &codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        return Ok((codex_home, command));
    }
    // Codex threads carry their own cwd, so one shared app-server can serve
    // every session of a profile.
    let prepare = || prepare_codex_home(&state.default_workdir, profile.codex_home_scope(), auth);
    // Shared and owned launches prepare a profile's home under one lock. A
    // delegation launch runs under the state lock, so it reuses the home as
    // last prepared instead of seeding it again.
    let codex_home = state
        .owned_codex_servers
        .prepared_home(profile, ownership, prepare)?;
    if auth == CodexHomeAuth::Managed {
        validate_managed_codex_home_path(&codex_home).map_err(|error| anyhow!(error))?;
    }
    let mut command = codex_command()?;
    command
        .arg("app-server")
        .args(["--listen", "stdio://"])
        .env("CODEX_HOME", &codex_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if profile.needs_filtered_shell() {
        // Codex resolves its shell from this process's PATH. Without a
        // PowerShell 7 on it, Codex uses Windows PowerShell 5.1, which its
        // read-only sandbox can start; delegated workspace-write threads also
        // select this process environment. Their sandbox and approval policy
        // still travel per thread. The Codex executable itself was resolved
        // above, before PATH changes; see `shared_codex_profile.rs`.
        let path = shared_codex_read_only_sandbox_path().ok_or_else(|| {
            anyhow!("cannot build the PATH for the sandbox-compatible Codex app-server")
        })?;
        command.env("PATH", path);
    }
    // This process hosts many TermAl sessions. Never let process-global
    // TermAl or Engram identity leak into all of them; each thread receives
    // its exact identity through `shell_environment_policy.set` instead.
    apply_agent_process_env(&mut command, None, None)?;
    Ok((codex_home, command))
}

/// Starts an app-server and its runtime threads. `owned` makes it a
/// delegation's own server, owned from the moment it starts.
pub(crate) fn start_shared_codex_runtime(
    state: AppState,
    codex_home: PathBuf,
    command: &mut Command,
    owned: Option<(SharedCodexProfile, OwnedCodexServerLaunch)>,
) -> Result<SharedCodexRuntime> {
    start_codex_runtime_process(state, codex_home, command, owned, None)
}
