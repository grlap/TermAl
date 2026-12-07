// Codex thread discovery + import — scans the SQLite thread databases
// Codex 0.153.4 keeps as state_5.sqlite under each selected current home,
// surfacing matching threads so the user can
// import historical conversations into TermAl as local sessions.
//
// Covers: `DiscoveredCodexThread` projection, scope/home candidate
// resolution, SQLite LIKE-pattern generation for cwd filtering, thread
// DB path resolution, discovered-field parsers (sandbox mode, approval
// policy, reasoning effort), cwd normalization, and the
// `apply_discovered_codex_thread` action that materializes a new session
// from the discovery payload.
//
// Extracted from state.rs into its own module so state.rs
// stays focused on the core state model.

use crate::delegations::DELEGATED_CHILD_SESSION_MARKER;
use crate::messages::session_message_count;
use crate::session_interaction::{set_record_codex_thread_state, set_record_external_session_id};
use crate::shared_codex_profile::SharedCodexProfile;
use crate::state::SessionRecord;
use crate::state_inner::is_delegated_child_bootstrap_title;
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{
    CodexApprovalPolicy, CodexReasoningEffort, CodexSandboxMode, CodexThreadState, Project,
    SessionStatus,
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path as FsPath, PathBuf};

/// Represents discovered Codex thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredCodexThread {
    pub(crate) approval_policy: Option<CodexApprovalPolicy>,
    pub(crate) archived: bool,
    pub(crate) cwd: String,
    pub(crate) id: String,
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<CodexReasoningEffort>,
    pub(crate) sandbox_mode: Option<CodexSandboxMode>,
    pub(crate) title: String,
}

#[derive(Default)]
pub(crate) struct DiscoveredCodexThreads {
    pub(crate) delegation_thread_ids: BTreeSet<String>,
    pub(crate) threads: Vec<DiscoveredCodexThread>,
    pub(crate) subagent_thread_ids: BTreeSet<String>,
}

pub(crate) const MAX_DISCOVERED_CODEX_THREADS_PER_HOME: usize = 500;

/// Collects Codex discovery scopes.
pub(crate) fn collect_codex_discovery_scopes(
    default_workdir: &str,
    projects: &[Project],
) -> Vec<PathBuf> {
    let mut scopes = Vec::new();
    let mut seen = HashSet::new();
    push_codex_home_candidate(
        &mut scopes,
        &mut seen,
        normalize_codex_discovery_path(FsPath::new(default_workdir)),
    );
    for project in projects {
        if project.remote_id == LOCAL_REMOTE_ID {
            push_codex_home_candidate(
                &mut scopes,
                &mut seen,
                normalize_codex_discovery_path(FsPath::new(&project.root_path)),
            );
        }
    }
    scopes
}

pub(crate) fn discover_codex_threads(
    default_workdir: &str,
    discovery_scopes: &[PathBuf],
) -> Result<DiscoveredCodexThreads> {
    let source_codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)
                .map(|home| home.join(".codex"))
        })
        .or_else(|| Some(PathBuf::from(default_workdir).join(".codex")));
    let termal_codex_root = resolve_termal_codex_discovery_root(default_workdir);
    discover_codex_threads_with_subagents_from_sources(
        source_codex_home.as_deref(),
        &termal_codex_root,
        discovery_scopes,
    )
}

#[cfg(test)]
pub(crate) fn discover_codex_threads_from_sources(
    source_codex_home: Option<&FsPath>,
    termal_codex_root: &FsPath,
    discovery_scopes: &[PathBuf],
) -> Result<Vec<DiscoveredCodexThread>> {
    Ok(discover_codex_threads_with_subagents_from_sources(
        source_codex_home,
        termal_codex_root,
        discovery_scopes,
    )?
    .threads)
}

pub(crate) fn discover_codex_threads_with_subagents_from_sources(
    source_codex_home: Option<&FsPath>,
    termal_codex_root: &FsPath,
    discovery_scopes: &[PathBuf],
) -> Result<DiscoveredCodexThreads> {
    let codex_homes = discover_codex_home_candidates(source_codex_home, termal_codex_root);
    discover_codex_threads_from_homes(&codex_homes, discovery_scopes)
}

pub(crate) fn discover_codex_home_candidates(
    source_codex_home: Option<&FsPath>,
    termal_codex_root: &FsPath,
) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    let mut seen = HashSet::new();

    for scope in ["shared-app-server"] {
        push_codex_home_candidate(&mut homes, &mut seen, termal_codex_root.join(scope));
    }

    let mut extra_termal_homes = fs::read_dir(termal_codex_root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| match entry.file_type() {
            Ok(file_type)
                if file_type.is_dir() && codex_home_scope_is_importable(&entry.path()) =>
            {
                Some(entry.path())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    extra_termal_homes.sort();
    for home in extra_termal_homes {
        push_codex_home_candidate(&mut homes, &mut seen, home);
    }

    push_codex_home_candidate(&mut homes, &mut seen, termal_codex_root.to_path_buf());

    if let Some(source_codex_home) = source_codex_home {
        push_codex_home_candidate(&mut homes, &mut seen, source_codex_home.to_path_buf());
    }

    homes
}

/// Handles Codex home scope is importable.
/// Dedicated sandbox app-server homes hold threads that the default process
/// cannot resume; an orphaned one is left
/// unimported rather than routed to a home that lacks it.
fn codex_home_scope_is_importable(path: &FsPath) -> bool {
    path.file_name()
        .and_then(|value| value.to_str())
        .map_or(true, |scope| {
            scope != "repl"
                && scope != SharedCodexProfile::ReadOnlySandbox.codex_home_scope()
                && scope != SharedCodexProfile::WorkspaceWriteSandbox.codex_home_scope()
        })
}

/// Pushes Codex home candidate.
fn push_codex_home_candidate(homes: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, home: PathBuf) {
    let key = normalize_codex_discovery_path(&home);
    if seen.insert(key) {
        homes.push(home);
    }
}

/// Resolves TermAl Codex discovery root.
fn resolve_termal_codex_discovery_root(default_workdir: &str) -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_workdir))
        .join(".termal")
        .join("codex-home")
}

pub(crate) fn discover_codex_threads_from_homes(
    codex_homes: &[PathBuf],
    discovery_scopes: &[PathBuf],
) -> Result<DiscoveredCodexThreads> {
    let mut discovery = DiscoveredCodexThreads::default();
    let mut seen_ids = HashSet::new();

    for codex_home in codex_homes {
        let home_discovery =
            discover_codex_threads_with_subagents_from_home(codex_home, discovery_scopes)?;
        for thread in home_discovery.threads {
            if seen_ids.insert(thread.id.clone()) {
                discovery.threads.push(thread);
            }
        }
        for thread_id in home_discovery.subagent_thread_ids {
            discovery.subagent_thread_ids.insert(thread_id);
        }
        for thread_id in home_discovery.delegation_thread_ids {
            discovery.delegation_thread_ids.insert(thread_id);
        }
    }

    // A stale copy of a thread can exist under more than one Codex home. A
    // non-root classification from any authoritative copy wins over an older
    // top-level-looking copy, so an internal child never leaks into discovery.
    discovery.threads.retain(|thread| {
        !discovery.subagent_thread_ids.contains(&thread.id)
            && !discovery.delegation_thread_ids.contains(&thread.id)
    });

    Ok(discovery)
}

#[cfg(test)]
pub(crate) fn discover_codex_threads_from_home(
    codex_home: &FsPath,
    discovery_scopes: &[PathBuf],
) -> Result<Vec<DiscoveredCodexThread>> {
    Ok(discover_codex_threads_with_subagents_from_home(codex_home, discovery_scopes)?.threads)
}

pub(crate) fn discover_codex_threads_with_subagents_from_home(
    codex_home: &FsPath,
    discovery_scopes: &[PathBuf],
) -> Result<DiscoveredCodexThreads> {
    let Some(database_path) = resolve_codex_threads_database_path(codex_home) else {
        if codex_home.is_dir() {
            eprintln!(
                "codex discovery> home '{}' has no usable state_5.sqlite (pinned to Codex 0.153.4); skipping thread import without trying alternate database names",
                codex_home.display()
            );
        }
        return Ok(DiscoveredCodexThreads::default());
    };
    if discovery_scopes.is_empty() {
        return Ok(DiscoveredCodexThreads::default());
    }

    let connection = rusqlite::Connection::open_with_flags(
        &database_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .with_context(|| format!("failed to open `{}`", database_path.display()))?;
    let query_scopes = collect_codex_discovery_query_scope_strings(discovery_scopes);
    let query_scope_patterns = query_scopes
        .iter()
        .flat_map(|scope| codex_discovery_scope_query_patterns(scope))
        .collect::<Vec<_>>();
    let normalized_scopes = discovery_scopes
        .iter()
        .map(|scope| normalize_codex_discovery_path(scope))
        .collect::<Vec<_>>();
    let scope_sql = query_scope_patterns
        .iter()
        .map(|_| "(cwd = ? OR cwd LIKE ? ESCAPE '\\')")
        .collect::<Vec<_>>()
        .join(" OR ");
    // Codex 0.153.4 defines both columns; only thread_source's value may be
    // absent. See the versioned schema evidence in current-agent-contracts.md.
    let subagent_predicate =
        "coalesce(thread_source, '') = 'subagent' or coalesce(source, '') like '{\"subagent\":%'";
    let subagent_filter = format!(" and not ({subagent_predicate})");

    // TermAl Codex delegation sessions are ordinary top-level Codex threads
    // from the app-server's perspective, so Codex's native `subagent` fields
    // cannot identify them. Current Codex persists the complete first user
    // message in `threads.title`; TermAl deliberately makes the structured
    // delegation bootstrap that first message. Use the reserved prefix only to
    // narrow candidates, then validate the complete marker shape in Rust. If a
    // future Codex build truncates or changes that title contract, validation
    // fails open: the row remains a normal importable thread instead of being
    // silently deleted as a child. The validated id set is also used by the
    // primary query below, so malformed or truncated prefix matches remain
    // ordinary importable threads instead of disappearing in SQL.
    let delegated_child_prompt_pattern =
        codex_discovery_like_prefix_pattern(DELEGATED_CHILD_SESSION_MARKER);
    let query = format!(
        "select id, cwd, title
         from threads
         where ({scope_sql}) and coalesce(title, '') like ? escape '\\'"
    );
    let mut statement = connection.prepare(&query)?;
    let mut params = Vec::with_capacity((query_scope_patterns.len() * 2) + 1);
    for (scope, like_pattern) in &query_scope_patterns {
        params.push(rusqlite::types::Value::from(scope.clone()));
        params.push(rusqlite::types::Value::from(like_pattern.clone()));
    }
    params.push(rusqlite::types::Value::from(delegated_child_prompt_pattern));
    let rows = statement.query_map(rusqlite::params_from_iter(params), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut discovery = DiscoveredCodexThreads::default();
    for row in rows {
        let (thread_id, cwd, title) = row?;
        if thread_id.trim().is_empty() || cwd.trim().is_empty() {
            continue;
        }
        if title
            .as_deref()
            .is_some_and(is_delegated_child_bootstrap_title)
            && normalized_scopes.iter().any(|scope| {
                codex_discovery_scope_contains(scope.to_string_lossy().as_ref(), FsPath::new(&cwd))
            })
        {
            discovery.delegation_thread_ids.insert(thread_id);
        }
    }

    // The query remains bounded after valid delegation children are filtered:
    // requesting `cap + classified children` guarantees enough ordered rows
    // to return the normal per-home cap without allowing child rows to crowd
    // out an older top-level conversation.
    let query_row_limit = i64::try_from(
        MAX_DISCOVERED_CODEX_THREADS_PER_HOME.saturating_add(discovery.delegation_thread_ids.len()),
    )
    .unwrap_or(i64::MAX);
    let query = format!(
        "select id, cwd, title, sandbox_policy, approval_mode, archived, model, reasoning_effort
         from threads
         where ({scope_sql}){subagent_filter}
         order by updated_at desc
         limit ?"
    );
    let mut statement = connection.prepare(&query)?;
    let mut params = Vec::with_capacity((query_scope_patterns.len() * 2) + 1);
    for (scope, like_pattern) in &query_scope_patterns {
        params.push(rusqlite::types::Value::from(scope.clone()));
        params.push(rusqlite::types::Value::from(like_pattern.clone()));
    }
    params.push(rusqlite::types::Value::from(query_row_limit));
    let rows = statement.query_map(rusqlite::params_from_iter(params), |row| {
        let sandbox_policy: Option<String> = row.get(3)?;
        let approval_mode: Option<String> = row.get(4)?;
        let model: Option<String> = row.get(6)?;
        let reasoning_effort: Option<String> = row.get(7)?;
        Ok(DiscoveredCodexThread {
            approval_policy: approval_mode
                .as_deref()
                .and_then(parse_discovered_codex_approval_policy),
            archived: row.get::<_, i64>(5)? != 0,
            cwd: row.get(1)?,
            id: row.get(0)?,
            model: model
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()),
            reasoning_effort: reasoning_effort
                .as_deref()
                .and_then(parse_discovered_codex_reasoning_effort),
            sandbox_mode: sandbox_policy
                .as_deref()
                .and_then(parse_discovered_codex_sandbox_mode),
            title: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        })
    })?;

    for row in rows {
        let thread = row?;
        if thread.id.trim().is_empty() || thread.cwd.trim().is_empty() {
            continue;
        }
        if !normalized_scopes.iter().any(|scope| {
            codex_discovery_scope_contains(
                scope.to_string_lossy().as_ref(),
                FsPath::new(&thread.cwd),
            )
        }) {
            continue;
        }
        if discovery.delegation_thread_ids.contains(&thread.id) {
            continue;
        }
        discovery.threads.push(thread);
        if discovery.threads.len() == MAX_DISCOVERED_CODEX_THREADS_PER_HOME {
            break;
        }
    }

    {
        let query = format!(
            "select id, cwd
             from threads
             where ({scope_sql}) and ({subagent_predicate})"
        );
        let mut statement = connection.prepare(&query)?;
        let mut params = Vec::with_capacity(query_scope_patterns.len() * 2);
        for (scope, like_pattern) in &query_scope_patterns {
            params.push(rusqlite::types::Value::from(scope.clone()));
            params.push(rusqlite::types::Value::from(like_pattern.clone()));
        }
        let rows = statement.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (thread_id, cwd) = row?;
            if thread_id.trim().is_empty() || cwd.trim().is_empty() {
                continue;
            }
            if normalized_scopes.iter().any(|scope| {
                codex_discovery_scope_contains(scope.to_string_lossy().as_ref(), FsPath::new(&cwd))
            }) {
                discovery.subagent_thread_ids.insert(thread_id);
            }
        }
    }

    Ok(discovery)
}

/// Collects Codex discovery query scope strings.
fn collect_codex_discovery_query_scope_strings(discovery_scopes: &[PathBuf]) -> Vec<String> {
    let mut scopes = Vec::new();
    let mut seen = HashSet::new();
    for scope in discovery_scopes {
        let raw = scope.to_string_lossy().to_string();
        if seen.insert(raw.clone()) {
            scopes.push(raw);
        }
        let normalized = normalize_codex_discovery_path(scope)
            .to_string_lossy()
            .to_string();
        if seen.insert(normalized.clone()) {
            scopes.push(normalized);
        }
    }
    scopes
}

/// Handles Codex discovery scope query patterns.
pub(crate) fn codex_discovery_scope_query_patterns(scope: &str) -> Vec<(String, String)> {
    let mut patterns = Vec::new();
    let mut seen = HashSet::new();
    let mut candidates = vec![scope.to_owned()];
    if scope.contains('/') {
        candidates.push(scope.replace('/', "\\"));
    }
    if scope.contains('\\') {
        candidates.push(scope.replace('\\', "/"));
    }

    for candidate in candidates {
        if seen.insert(candidate.clone()) {
            patterns.push((candidate.clone(), codex_discovery_like_pattern(&candidate)));
        }
    }

    patterns
}

/// Handles Codex discovery like pattern.
fn codex_discovery_like_pattern(scope: &str) -> String {
    let separator = if scope.contains('\\') { '\\' } else { '/' };
    let prefix = if scope.ends_with(separator) {
        scope.to_owned()
    } else {
        format!("{scope}{separator}")
    };
    // The separator is literal too: an unescaped backslash would escape '%'.
    codex_discovery_like_prefix_pattern(&prefix)
}

pub(crate) fn codex_discovery_like_prefix_pattern(prefix: &str) -> String {
    format!("{}%", codex_discovery_escape_like_literal(prefix))
}

fn codex_discovery_escape_like_literal(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Selects the supported Codex 0.153.4 state database, never a guessed version.
/// The filename is pinned by codex-rs/state/src/sqlite.rs at that release.
pub(crate) fn resolve_codex_threads_database_path(codex_home: &FsPath) -> Option<PathBuf> {
    let path = codex_home.join("state_5.sqlite");
    path.metadata()
        .ok()
        .filter(|metadata| metadata.is_file() && metadata.len() > 0)
        .map(|_| path)
}

/// Parses discovered Codex sandbox mode.
fn parse_discovered_codex_sandbox_mode(value: &str) -> Option<CodexSandboxMode> {
    let payload: Value = serde_json::from_str(value).ok()?;
    match payload.get("type").and_then(Value::as_str) {
        Some("read-only") => Some(CodexSandboxMode::ReadOnly),
        Some("workspace-write") => Some(CodexSandboxMode::WorkspaceWrite),
        Some("danger-full-access") => Some(CodexSandboxMode::DangerFullAccess),
        _ => None,
    }
}

/// Parses discovered Codex approval policy.
fn parse_discovered_codex_approval_policy(value: &str) -> Option<CodexApprovalPolicy> {
    match value.trim().to_ascii_lowercase().as_str() {
        "untrusted" => Some(CodexApprovalPolicy::Untrusted),
        "on-failure" => Some(CodexApprovalPolicy::OnFailure),
        "on-request" => Some(CodexApprovalPolicy::OnRequest),
        "auto-approve" => Some(CodexApprovalPolicy::AutoApprove),
        "never" => Some(CodexApprovalPolicy::Never),
        _ => None,
    }
}

/// Parses discovered Codex reasoning effort.
fn parse_discovered_codex_reasoning_effort(value: &str) -> Option<CodexReasoningEffort> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" => Some(CodexReasoningEffort::None),
        "minimal" => Some(CodexReasoningEffort::Minimal),
        "low" => Some(CodexReasoningEffort::Low),
        "medium" => Some(CodexReasoningEffort::Medium),
        "high" => Some(CodexReasoningEffort::High),
        "xhigh" => Some(CodexReasoningEffort::XHigh),
        "max" => Some(CodexReasoningEffort::Max),
        "ultra" => Some(CodexReasoningEffort::Ultra),
        _ => None,
    }
}

/// Handles Codex discovery scope contains.
pub(crate) fn codex_discovery_scope_contains(root_path: &str, candidate_path: &FsPath) -> bool {
    let root = normalize_codex_discovery_path(FsPath::new(root_path));
    let candidate = normalize_codex_discovery_path(candidate_path);
    candidate == root || candidate.starts_with(root)
}

/// Normalizes Codex discovery path.
fn normalize_codex_discovery_path(path: &FsPath) -> PathBuf {
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    fs::canonicalize(&resolved).unwrap_or(resolved)
}

// The existing-session path preserves prompt settings. Select an actual
// metadata refresh before its caller obtains stamped mutable access.
pub(crate) fn discovered_codex_thread_refresh_needed(
    record: &SessionRecord,
    thread: &DiscoveredCodexThread,
    project_id: &str,
) -> bool {
    record.session.workdir != thread.cwd
        || record.session.project_id.as_deref() != Some(project_id)
        || record.external_session_id.as_deref() != Some(thread.id.as_str())
        || record.session.external_session_id.as_deref() != Some(thread.id.as_str())
        || record.session.codex_thread_state != Some(discovered_codex_thread_state(thread))
        || (session_message_count(record) == 0
            && record.session.status == SessionStatus::Idle
            && record.session.preview != discovered_codex_thread_preview(thread))
}

fn discovered_codex_thread_state(thread: &DiscoveredCodexThread) -> CodexThreadState {
    if thread.archived {
        CodexThreadState::Archived
    } else {
        CodexThreadState::Active
    }
}

fn discovered_codex_thread_preview(thread: &DiscoveredCodexThread) -> &'static str {
    if thread.archived {
        "Archived Codex thread ready to reopen."
    } else {
        "Ready to continue this Codex thread."
    }
}

/// Applies discovered Codex thread.
pub(crate) fn apply_discovered_codex_thread(
    record: &mut SessionRecord,
    thread: &DiscoveredCodexThread,
    overwrite_prompt_settings: bool,
) {
    // Keep discovered_codex_thread_refresh_needed in sync with every field
    // this function writes when overwrite_prompt_settings is false.
    set_record_external_session_id(record, Some(thread.id.clone()));
    set_record_codex_thread_state(record, discovered_codex_thread_state(thread));

    if overwrite_prompt_settings {
        if let Some(model) = thread.model.as_ref() {
            record.session.model = model.clone();
        }
        if let Some(sandbox_mode) = thread.sandbox_mode {
            record.codex_sandbox_mode = sandbox_mode;
            record.session.sandbox_mode = Some(sandbox_mode);
        }
        if let Some(approval_policy) = thread.approval_policy {
            record.codex_approval_policy = approval_policy;
            record.session.approval_policy = Some(approval_policy);
        }
        if let Some(reasoning_effort) = thread.reasoning_effort {
            record.codex_reasoning_effort = reasoning_effort;
            record.session.reasoning_effort = Some(reasoning_effort);
        }
    }

    if session_message_count(record) == 0 && matches!(record.session.status, SessionStatus::Idle) {
        record.session.preview = discovered_codex_thread_preview(thread).to_owned();
    }
}
