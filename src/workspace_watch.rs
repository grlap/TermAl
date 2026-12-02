// Workspace file-watcher — filesystem notifications from `notify` translated
// into `WorkspaceFileChangeEvent`s and fanned out via `workspace_file_changes`
// SSE events so the UI's diff / source / git / file-tree panels can refresh
// only the touched scopes.
//
// Covers: watcher thread (`run_workspace_file_watcher`), watched-root
// reconciliation (`reconcile_workspace_file_watch_roots`), scope collection
// from projects + sessions (`collect_workspace_file_watch_scopes`),
// root-path canonicalization, nested-root pruning, notify-event translation,
// change-kind coalescing (delete+create → Modified), and ignored-path filtering
// below the deepest selected root, preserving notifications that cover a root
// even when it lies below another root's `.git/`, `target/`, etc.
//
// Extracted from state.rs into its own module so state.rs
// stays focused on the core state model.

use super::*;

#[path = "workspace_watch_observation.rs"]
mod workspace_watch_observation;
pub(crate) use workspace_watch_observation::*;
#[path = "workspace_watch_pending.rs"]
mod workspace_watch_pending;
pub(crate) use workspace_watch_pending::*;
#[path = "workspace_watch_ignore.rs"]
mod workspace_watch_ignore;
pub(crate) use workspace_watch_ignore::*;

// Display/transport limits are independent of the pending generation's
// storage budget. Authority observers receive the original facts first.
pub(crate) const WORKSPACE_PUBLICATION_ENTRIES: usize = 32;
const WORKSPACE_PUBLICATION_SAMPLE: usize = 16;
pub(crate) const WORKSPACE_PUBLICATION_PATH_BYTES: usize = 8 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspacePublicationSummary {
    pub(crate) observed_changes: usize,
    sampled_paths: usize,
}

pub(crate) fn bound_workspace_publication(
    changes: Vec<WorkspaceFileChangeEvent>,
) -> (
    Vec<WorkspaceFileChangeEvent>,
    Option<WorkspacePublicationSummary>,
) {
    let path_bytes = changes
        .iter()
        .map(|change| {
            change.path.len()
                + change.root_path.as_ref().map_or(0, String::len)
                + change.session_id.as_ref().map_or(0, String::len)
        })
        .sum::<usize>();
    if changes.len() <= WORKSPACE_PUBLICATION_ENTRIES
        && path_bytes <= WORKSPACE_PUBLICATION_PATH_BYTES
    {
        return (changes, None);
    }
    let observed_changes = changes.len();
    let mut covering = changes
        .first()
        .and_then(|change| FsPath::new(&change.path).parent())
        .map(FsPath::to_path_buf)
        .unwrap_or_default();
    for change in &changes {
        while !covering.as_os_str().is_empty() && !FsPath::new(&change.path).starts_with(&covering)
        {
            if !covering.pop() {
                covering.clear();
            }
        }
    }
    // Very long prefixes and disjoint roots use the existing global marker.
    if covering.as_os_str().len() > 1024 {
        covering.clear();
    }
    let mut bytes = covering.as_os_str().len();
    let mut sample = Vec::new();
    for change in changes {
        let cost = change.path.len()
            + change.root_path.as_ref().map_or(0, String::len)
            + change.session_id.as_ref().map_or(0, String::len);
        if sample.len() < WORKSPACE_PUBLICATION_SAMPLE
            && bytes + cost <= WORKSPACE_PUBLICATION_PATH_BYTES
        {
            bytes += cost;
            sample.push(change);
        }
    }
    let sampled_paths = sample.len();
    sample.push(WorkspaceFileChangeEvent {
        path: covering.to_string_lossy().into_owned(),
        kind: WorkspaceFileChangeKind::Subtree,
        root_path: None,
        session_id: None,
        mtime_ms: None,
        size_bytes: None,
    });
    (
        sample,
        Some(WorkspacePublicationSummary {
            observed_changes,
            sampled_paths,
        }),
    )
}

#[cfg(not(test))]
const WORKSPACE_FILE_WATCH_ROOT_REFRESH_MS: Duration = Duration::from_secs(2);
#[cfg(not(test))]
const WORKSPACE_FILE_WATCH_RECV_TIMEOUT_MS: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub(crate) struct WorkspaceFileWatchScope {
    pub(crate) root_path: PathBuf,
    pub(crate) session_id: Option<String>,
}

#[cfg(not(test))]
pub(crate) fn run_workspace_file_watcher(state: AppState) {
    // Each event carries when its notification reached the host, before it
    // waits behind earlier events: the Engram fence judges a change by it.
    // The diagnostic observation is captured beside it and authorizes nothing.
    let (live_watch_roots, has_active_engram_checks) = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.live_watch_roots = Some(live_watch_roots);
    pending.has_active_engram_checks = Some(has_active_engram_checks);
    let pending = Arc::new(Mutex::new(pending));
    let callback_pending = Arc::clone(&pending);
    // Only a wake is queued. The bounded trie owns all pending path state.
    let (event_tx, event_rx) = mpsc::sync_channel::<()>(1);
    let mut watcher = match RecommendedWatcher::new(
        move |result: notify::Result<NotifyEvent>| {
            let arrival = EngramHost::watcher_arrival_now();
            let now = std::time::Instant::now();
            let mut pending = callback_pending
                .lock()
                .expect("workspace pending mutex poisoned");
            let log_error = result.is_err() && pending.error_log_due(now);
            pending.ingest(result, arrival, now);
            let has_pending = pending.oldest.is_some();
            drop(pending);
            if log_error {
                eprintln!(
                    "file watch> workspace watcher error; invalidating all roots (rate limited to once per 30s)"
                );
            }
            if has_pending {
                let _ = event_tx.try_send(());
            }
        },
        NotifyConfig::default(),
    ) {
        Ok(watcher) => watcher,
        Err(err) => {
            eprintln!("file watch> failed to start workspace watcher: {err}");
            return;
        }
    };

    let mut watched_roots = BTreeSet::<PathBuf>::new();
    let mut watch_scopes = Vec::<WorkspaceFileWatchScope>::new();
    let mut next_root_refresh_at = std::time::Instant::now();

    loop {
        let now = std::time::Instant::now();
        if now >= next_root_refresh_at {
            reconcile_workspace_file_watch_roots(
                &state,
                &mut watcher,
                &mut watched_roots,
                &mut watch_scopes,
                &pending,
            );
            next_root_refresh_at = now + WORKSPACE_FILE_WATCH_ROOT_REFRESH_MS;
        }

        match event_rx.recv_timeout(WORKSPACE_FILE_WATCH_RECV_TIMEOUT_MS) {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let batch = {
            let mut pending = pending.lock().expect("workspace pending mutex poisoned");
            if pending.due(std::time::Instant::now()) {
                pending.take()
            } else {
                Vec::new()
            }
        };
        state.process_workspace_dirty_batch(batch);
    }
}

pub(crate) fn reconcile_workspace_pending_watch_roots(
    state: &AppState,
    pending: &Mutex<WorkspacePendingChanges>,
) -> Vec<WorkspaceFileWatchScope> {
    let (next_scopes, captured_generation) =
        collect_workspace_file_watch_scopes_with_generation(state);
    let next_watch_roots: Vec<PathBuf> = next_scopes
        .iter()
        .map(|scope| scope.root_path.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    {
        let mut pending = pending.lock().expect("workspace pending mutex poisoned");
        pending.watch_roots = next_watch_roots;
        if let Some(live) = &pending.live_watch_roots {
            live.lock()
                .expect("workspace live watch roots mutex poisoned")
                .prune_through(captured_generation);
        }
    }
    next_scopes
}

#[cfg(not(test))]
fn reconcile_workspace_file_watch_roots(
    state: &AppState,
    watcher: &mut RecommendedWatcher,
    watched_roots: &mut BTreeSet<PathBuf>,
    watch_scopes: &mut Vec<WorkspaceFileWatchScope>,
    pending: &Mutex<WorkspacePendingChanges>,
) {
    let next_scopes = reconcile_workspace_pending_watch_roots(state, pending);
    let next_roots = prune_nested_workspace_file_watch_roots(
        next_scopes
            .iter()
            .map(|scope| scope.root_path.clone())
            .collect::<Vec<_>>(),
    );
    let next_root_set = next_roots.iter().cloned().collect::<BTreeSet<_>>();
    for root in watched_roots
        .difference(&next_root_set)
        .cloned()
        .collect::<Vec<_>>()
    {
        if let Err(err) = watcher.unwatch(&root) {
            eprintln!("file watch> failed to unwatch {}: {err}", root.display());
        }
        watched_roots.remove(&root);
    }

    for root in next_roots {
        if watched_roots.contains(&root) {
            continue;
        }

        match watcher.watch(&root, RecursiveMode::Recursive) {
            Ok(()) => {
                watched_roots.insert(root);
            }
            Err(err) => {
                eprintln!("file watch> failed to watch {}: {err}", root.display());
            }
        }
    }

    *watch_scopes = next_scopes;
}

pub(crate) fn collect_workspace_file_watch_scopes(
    state: &AppState,
) -> Vec<WorkspaceFileWatchScope> {
    collect_workspace_file_watch_scopes_with_generation(state).0
}

fn collect_workspace_file_watch_scopes_with_generation(
    state: &AppState,
) -> (Vec<WorkspaceFileWatchScope>, u64) {
    let (roots, captured_generation) = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let captured_generation = inner
            .workspace_watch_live_roots
            .lock()
            .expect("workspace live watch roots mutex poisoned")
            .current_generation();
        let local_project_ids = inner
            .projects
            .iter()
            .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
            .map(|project| project.id.as_str())
            .collect::<HashSet<_>>();
        let mut roots = Vec::new();
        for project in &inner.projects {
            if project.remote_id == LOCAL_REMOTE_ID {
                roots.push((project.root_path.clone(), None));
            }
        }
        let mut any_active_checks = false;
        for record in &inner.sessions {
            if !record.is_local_session() {
                continue;
            }
            if !record.engram.active_turn_checks.is_empty()
                || !record.engram.carried_checks.is_empty()
            {
                any_active_checks = true;
            }

            let is_local_session = record
                .session
                .project_id
                .as_deref()
                .map(|project_id| local_project_ids.contains(project_id))
                .unwrap_or(true);
            if is_local_session {
                roots.push((
                    record.session.workdir.clone(),
                    Some(record.session.id.clone()),
                ));
                if let Some(source) = record.engram.observed_source_root() {
                    roots.push((source.root.clone(), Some(record.session.id.clone())));
                }
                for check in &record.engram.active_turn_checks {
                    roots.push((
                        check.target.root.to_string_lossy().into_owned(),
                        Some(record.session.id.clone()),
                    ));
                }
                for carried in &record.engram.carried_checks {
                    roots.push((
                        carried.check.target.root.to_string_lossy().into_owned(),
                        Some(record.session.id.clone()),
                    ));
                }
            }
        }
        inner
            .workspace_watch_has_active_checks
            .store(any_active_checks, std::sync::atomic::Ordering::Release);
        (roots, captured_generation)
    };

    let mut scopes = roots
        .into_iter()
        .filter_map(|(root, session_id)| {
            canonical_workspace_file_watch_root(&root).map(|root_path| WorkspaceFileWatchScope {
                root_path,
                session_id,
            })
        })
        .collect::<Vec<_>>();
    scopes.sort_by(|left, right| {
        left.root_path
            .cmp(&right.root_path)
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    scopes.dedup_by(|left, right| {
        left.root_path == right.root_path && left.session_id == right.session_id
    });
    (scopes, captured_generation)
}

pub(crate) fn canonical_workspace_file_watch_root(root: &str) -> Option<PathBuf> {
    let trimmed = root.trim();
    if trimmed.is_empty() {
        return None;
    }

    let canonical = fs::canonicalize(trimmed).ok()?;
    canonical
        .is_dir()
        .then(|| normalize_user_facing_path(&canonical))
}

pub(crate) fn prune_nested_workspace_file_watch_roots(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort_by_key(|root| root.components().count());
    let mut pruned = Vec::<PathBuf>::new();
    for root in roots {
        if pruned.iter().any(|existing| root.starts_with(existing)) {
            continue;
        }
        pruned.push(root);
    }
    pruned
}

#[cfg(test)]
pub(crate) fn workspace_file_changes_from_notify_event(
    event: &NotifyEvent,
    watch_scopes: &[WorkspaceFileWatchScope],
) -> Vec<WorkspaceFileChangeEvent> {
    let Some(kind) = workspace_file_change_kind(&event.kind) else {
        return Vec::new();
    };
    let roots = watch_scopes
        .iter()
        .map(|scope| scope.root_path.clone())
        .collect::<Vec<_>>();

    event
        .paths
        .iter()
        .filter(|path| !workspace_file_event_is_ignored(path, &roots))
        .filter(|path| !workspace_directory_metadata_hint(&event.kind, path))
        .flat_map(|path| workspace_file_changes_from_path(path, kind, watch_scopes))
        .collect()
}

/// Windows reports attribute/security changes as Modify(Any), including for
/// directories. A directory's metadata hint is not a write to its children:
/// those have their own paths. Keep namespace events even when a replacement
/// directory already exists, and never excuse a file write from equal endpoint
/// contents (a real write may have been restored before notification handling).
pub(super) fn workspace_directory_metadata_hint(kind: &NotifyEventKind, path: &FsPath) -> bool {
    if !matches!(
        kind,
        NotifyEventKind::Modify(
            notify::event::ModifyKind::Any | notify::event::ModifyKind::Metadata(_)
        )
    ) || !path.is_absolute()
        || path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return false;
    }
    // Classify the entry without following a link. Also refuse an alias in
    // any ancestor: observing a plain target directory is not evidence that
    // its namespace did not change through a symlink or junction.
    for entry in path.ancestors() {
        let Ok(metadata) = fs::symlink_metadata(entry) else {
            return false;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return false;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return false;
            }
        }
    }
    true
}

fn workspace_file_change_kind(kind: &NotifyEventKind) -> Option<WorkspaceFileChangeKind> {
    match kind {
        NotifyEventKind::Access(_) => None,
        NotifyEventKind::Create(_) => Some(WorkspaceFileChangeKind::Created),
        NotifyEventKind::Modify(_) => Some(WorkspaceFileChangeKind::Modified),
        NotifyEventKind::Remove(_) => Some(WorkspaceFileChangeKind::Deleted),
        NotifyEventKind::Any | NotifyEventKind::Other => Some(WorkspaceFileChangeKind::Other),
    }
}

pub(crate) fn merge_workspace_file_change_kind(
    current: WorkspaceFileChangeKind,
    next: WorkspaceFileChangeKind,
) -> WorkspaceFileChangeKind {
    match (current, next) {
        (WorkspaceFileChangeKind::Subtree, _) | (_, WorkspaceFileChangeKind::Subtree) => {
            WorkspaceFileChangeKind::Subtree
        }
        (WorkspaceFileChangeKind::Deleted, WorkspaceFileChangeKind::Created)
        | (WorkspaceFileChangeKind::Created, WorkspaceFileChangeKind::Deleted) => {
            WorkspaceFileChangeKind::Modified
        }
        (WorkspaceFileChangeKind::Deleted, _) | (_, WorkspaceFileChangeKind::Deleted) => {
            WorkspaceFileChangeKind::Deleted
        }
        (WorkspaceFileChangeKind::Created, _) | (_, WorkspaceFileChangeKind::Created) => {
            WorkspaceFileChangeKind::Created
        }
        (WorkspaceFileChangeKind::Modified, _) | (_, WorkspaceFileChangeKind::Modified) => {
            WorkspaceFileChangeKind::Modified
        }
        _ => WorkspaceFileChangeKind::Other,
    }
}

pub(crate) fn workspace_file_changes_from_path(
    path: &FsPath,
    kind: WorkspaceFileChangeKind,
    watch_scopes: &[WorkspaceFileWatchScope],
) -> Vec<WorkspaceFileChangeEvent> {
    let metadata = fs::metadata(path).ok();
    let normalized_path = normalize_user_facing_path(path);
    let path_string = normalized_path.to_string_lossy().into_owned();
    let mtime_ms = metadata.as_ref().and_then(file_metadata_mtime_ms);
    let size_bytes = metadata.as_ref().map(|metadata| metadata.len());
    let mut matching_scopes = watch_scopes
        .iter()
        .filter(|scope| normalized_path.starts_with(&scope.root_path))
        .collect::<Vec<_>>();
    matching_scopes.sort_by(|left, right| {
        right
            .root_path
            .components()
            .count()
            .cmp(&left.root_path.components().count())
            .then_with(|| left.session_id.cmp(&right.session_id))
    });

    if matching_scopes.is_empty() {
        return vec![WorkspaceFileChangeEvent {
            path: path_string,
            kind,
            root_path: None,
            session_id: None,
            mtime_ms,
            size_bytes,
        }];
    }

    let mut seen = HashSet::<(PathBuf, Option<String>)>::new();
    matching_scopes
        .into_iter()
        .filter_map(|scope| {
            let key = (scope.root_path.clone(), scope.session_id.clone());
            if !seen.insert(key) {
                return None;
            }

            Some(WorkspaceFileChangeEvent {
                path: path_string.clone(),
                kind,
                root_path: Some(scope.root_path.to_string_lossy().into_owned()),
                session_id: scope.session_id.clone(),
                mtime_ms,
                size_bytes,
            })
        })
        .collect()
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn workspace_file_change_event_key(change: &WorkspaceFileChangeEvent) -> String {
    format!(
        "{}\0{}\0{}",
        change.root_path.as_deref().unwrap_or(""),
        change.session_id.as_deref().unwrap_or(""),
        change.path
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceEventClass {
    Observe,
    RootScratch(PathBuf),
    Ignored,
}

fn is_root_scratch_component(path: &FsPath, root: &FsPath) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    relative.components().next() == Some(std::path::Component::Normal(std::ffi::OsStr::new(".tmp")))
}

fn is_hard_ignored_workspace_file_event_path(path: &FsPath, root: &FsPath) -> bool {
    const IGNORED_COMPONENTS: &[&str] = &[
        ".beads",
        ".collab",
        ".git",
        ".hg",
        ".svn",
        ".termal",
        ".next",
        ".nuxt",
        ".vite",
        "dist",
        "node_modules",
        "target",
    ];

    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    relative.components().any(|component| {
        let value = component.as_os_str().to_string_lossy();
        IGNORED_COMPONENTS
            .iter()
            .any(|ignored| value.eq_ignore_ascii_case(ignored))
    })
}

#[cfg(test)]
pub(crate) fn is_ignored_workspace_file_event_path(path: &FsPath, root: &FsPath) -> bool {
    // Match only the root-level exact lowercase `.tmp` scratch directory,
    // aligned with `engram_is_worktree_scratch` so nested `src/.tmp` paths and
    // uppercase `.TMP` directories (including case-sensitive Windows folders)
    // remain observable.
    is_root_scratch_component(path, root) || is_hard_ignored_workspace_file_event_path(path, root)
}

#[cfg(test)]
pub(crate) fn workspace_file_event_is_ignored(path: &FsPath, roots: &[PathBuf]) -> bool {
    workspace_file_event_classification(path, roots, &[]) != WorkspaceEventClass::Observe
}

pub(crate) fn workspace_file_event_classification(
    path: &FsPath,
    roots: &[PathBuf],
    extra_roots: &[PathBuf],
) -> WorkspaceEventClass {
    let path = normalize_user_facing_path(path);
    if path
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return WorkspaceEventClass::Observe;
    }
    // A covering notification can include a separately watched repository
    // below a parent's build directory. Keep that root's coverage intact.
    if roots
        .iter()
        .chain(extra_roots.iter())
        .any(|root| root.starts_with(&path))
    {
        return WorkspaceEventClass::Observe;
    }
    // Paths outside all known roots remain observable. The drain rechecks
    // against current state before notifying any consumer.
    let Some(root) = roots
        .iter()
        .chain(extra_roots.iter())
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
    else {
        return WorkspaceEventClass::Observe;
    };
    if is_hard_ignored_workspace_file_event_path(&path, root) {
        WorkspaceEventClass::Ignored
    } else if is_root_scratch_component(&path, root) {
        WorkspaceEventClass::RootScratch(root.clone())
    } else {
        WorkspaceEventClass::Observe
    }
}

fn workspace_metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Checks whether a root-level `.tmp/` path beneath `root` traverses a symlink
/// or Windows reparse point (or an intermediate directory that disappeared
/// before drain), in which case it may alias tracked source outside `.tmp/` and
/// must be forwarded to Engram's canonical interference routing. Plain `.tmp/`
/// directories and plain/deleted leaf files return `false`.
pub(super) fn workspace_scratch_path_may_alias(path: &FsPath, root: &FsPath) -> bool {
    let normalized = normalize_user_facing_path(path);
    let Ok(relative) = normalized.strip_prefix(root) else {
        return false;
    };
    let components: Vec<_> = relative.components().collect();
    if components.is_empty() {
        return false;
    }
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let is_last = index + 1 == components.len();
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if workspace_metadata_is_link_or_reparse(&metadata) {
                    return true;
                }
            }
            Err(_) => {
                // An intermediate directory disappearing before drain could
                // have been a transient symlink/junction; a missing leaf inside
                // a confirmed plain directory cannot redirect into source.
                if !is_last {
                    return true;
                }
            }
        }
    }
    false
}
