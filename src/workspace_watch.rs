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
            let (log_error, has_pending) =
                ingest_workspace_notify_event(&callback_pending, result, arrival, now);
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

        let (batch, drain_id) = {
            let mut pending = pending.lock().expect("workspace pending mutex poisoned");
            let now = std::time::Instant::now();
            if pending.due(now) {
                pending.take_at_for_drain(now)
            } else {
                (Vec::new(), None)
            }
        };
        state.process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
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

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH: std::cell::RefCell<Option<(PathBuf, std::io::ErrorKind)>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX: std::cell::RefCell<Option<(PathBuf, std::io::ErrorKind)>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_WORKSPACE_WATCH_AFTER_PROBE_HOOK: std::cell::RefCell<Option<(PathBuf, Box<dyn FnOnce()>)>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn workspace_watch_symlink_metadata(path: &FsPath) -> std::io::Result<fs::Metadata> {
    #[cfg(test)]
    let normalized = {
        TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|count| count.set(count.get() + 1));
        let normalized = normalize_user_facing_path(path);
        if let Some(kind) = TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|(target, _)| *target == normalized)
                .map(|(_, kind)| *kind)
        }) {
            return Err(std::io::Error::new(kind, "injected test metadata failure"));
        }
        if let Some(kind) = TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|(prefix, _)| normalized != *prefix && normalized.starts_with(prefix))
                .map(|(_, kind)| *kind)
        }) {
            return Err(std::io::Error::new(
                kind,
                "injected test prefix metadata failure",
            ));
        }
        normalized
    };
    let result = fs::symlink_metadata(path);
    #[cfg(test)]
    {
        let hook = TEST_WORKSPACE_WATCH_AFTER_PROBE_HOOK.with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard
                .as_ref()
                .is_some_and(|(target, _)| *target == normalized)
            {
                guard.take().map(|(_, cb)| cb)
            } else {
                None
            }
        });
        if let Some(cb) = hook {
            cb();
        }
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScratchComponentMetadata {
    ConfirmedPlainDir,
    ConfirmedPlainNonDir,
    ConfirmedLink,
    Missing,
    AccessOrIoError,
}

/// Strictly per-drain-batch metadata lookup memo. Never retained across drain
/// batches so symlink/junction retargeting between batches is always observed
/// fresh; any path with a namespace event in the same batch bypasses the memo.
#[derive(Default)]
pub(super) struct WorkspaceBatchMetadataCache {
    namespace_touched: HashSet<PathBuf>,
    plain_dir_cache: HashMap<PathBuf, bool>,
    scratch_component_cache: HashMap<PathBuf, ScratchComponentMetadata>,
}

impl WorkspaceBatchMetadataCache {
    pub(super) fn from_batch(batch: &[(PathBuf, WorkspaceDirtyFact)]) -> Self {
        let mut namespace_touched = HashSet::new();
        for (path, fact) in batch {
            if fact.kind == WorkspaceFileChangeKind::Subtree
                || fact.namespace_event
                || is_scratch_namespace_event_kind(fact.raw_kind)
            {
                let normalized = normalize_user_facing_path(path);
                if !normalized.as_os_str().is_empty() {
                    namespace_touched.insert(normalized);
                }
            }
        }
        Self {
            namespace_touched,
            plain_dir_cache: HashMap::new(),
            scratch_component_cache: HashMap::new(),
        }
    }

    fn is_plain_non_link_dir(&mut self, entry: &FsPath) -> bool {
        let normalized = normalize_user_facing_path(entry);
        let cache_key = entry.to_path_buf();
        let skip_cache = self.namespace_touched.contains(&normalized);
        if !skip_cache {
            if let Some(&cached) = self.plain_dir_cache.get(&cache_key) {
                return cached;
            }
        }
        let plain = workspace_watch_symlink_metadata(entry).is_ok_and(|metadata| {
            metadata.is_dir() && !workspace_path_is_link_or_reparse(entry, &metadata)
        });
        if !skip_cache {
            self.plain_dir_cache.insert(cache_key, plain);
        }
        plain
    }

    pub(crate) fn scratch_component_status(
        &mut self,
        entry: &FsPath,
        is_last: bool,
    ) -> ScratchComponentMetadata {
        let normalized = normalize_user_facing_path(entry);
        // Key the no-follow metadata memo by the native entry spelling (not
        // `normalized`) so macOS `/var` (symlink) and `/private/var` (plain
        // dir) never collide in the cache while event invalidation still
        // matches via `normalized`.
        let cache_key = entry.to_path_buf();
        let skip_cache = is_last || self.namespace_touched.contains(&normalized);
        if !skip_cache {
            if let Some(&cached) = self.scratch_component_cache.get(&cache_key) {
                return cached;
            }
        }
        let status = match workspace_watch_symlink_metadata(entry) {
            Ok(metadata) if workspace_path_is_link_or_reparse(entry, &metadata) => {
                ScratchComponentMetadata::ConfirmedLink
            }
            Ok(metadata) if metadata.is_dir() => ScratchComponentMetadata::ConfirmedPlainDir,
            Ok(_) => ScratchComponentMetadata::ConfirmedPlainNonDir,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                ScratchComponentMetadata::Missing
            }
            Err(_) => ScratchComponentMetadata::AccessOrIoError,
        };
        if !skip_cache {
            self.scratch_component_cache.insert(cache_key, status);
        }
        status
    }
}

/// Windows reports attribute/security changes as Modify(Any), including for
/// directories. A directory's metadata hint is not a write to its children:
/// those have their own paths. Keep namespace events even when a replacement
/// directory already exists, and never excuse a file write from equal endpoint
/// contents (a real write may have been restored before notification handling).
#[cfg(test)]
pub(super) fn workspace_directory_metadata_hint(kind: &NotifyEventKind, path: &FsPath) -> bool {
    let mut cache = WorkspaceBatchMetadataCache::default();
    workspace_directory_metadata_hint_cached(kind, path, &mut cache)
}

pub(super) fn workspace_directory_metadata_hint_cached(
    kind: &NotifyEventKind,
    path: &FsPath,
    cache: &mut WorkspaceBatchMetadataCache,
) -> bool {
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
        if !cache.is_plain_non_link_dir(entry) {
            return false;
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

fn hard_ignored_workspace_subtree_root(path: &FsPath, root: &FsPath) -> Option<PathBuf> {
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

    let relative = path.strip_prefix(root).ok()?;
    let mut prefix = root.to_path_buf();
    for component in relative.components() {
        prefix.push(component.as_os_str());
        let value = component.as_os_str().to_string_lossy();
        if IGNORED_COMPONENTS
            .iter()
            .any(|ignored| value.eq_ignore_ascii_case(ignored))
        {
            return Some(prefix);
        }
    }
    None
}

pub(super) fn workspace_ignored_subtree_root(
    path: &FsPath,
    roots: &[PathBuf],
    extra_roots: &[PathBuf],
) -> Option<PathBuf> {
    let normalized = normalize_user_facing_path(path);
    let root = roots
        .iter()
        .chain(extra_roots.iter())
        .filter(|root| normalized.starts_with(root))
        .max_by_key(|root| root.components().count())?;
    hard_ignored_workspace_subtree_root(&normalized, root)
}

fn is_hard_ignored_workspace_file_event_path(path: &FsPath, root: &FsPath) -> bool {
    hard_ignored_workspace_subtree_root(path, root).is_some()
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
    // Check root-level `.tmp` scratch before hard-ignored build directory names
    // so a symlink/junction such as `.tmp/target -> src` is still routed to
    // active-check scratch alias inspection instead of being silently dropped.
    if is_root_scratch_component(&path, root) {
        WorkspaceEventClass::RootScratch(root.clone())
    } else if is_hard_ignored_workspace_file_event_path(&path, root) {
        WorkspaceEventClass::Ignored
    } else {
        WorkspaceEventClass::Observe
    }
}

#[cfg(windows)]
fn windows_encode_wide_for_api(path: &FsPath) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let raw = path.as_os_str().to_string_lossy();
    let trimmed = if raw.len() > 3 && !raw.ends_with(":\\") && !raw.ends_with(":/") {
        raw.trim_end_matches(['\\', '/'])
    } else {
        raw.as_ref()
    };
    let normalized = trimmed.replace('/', "\\");
    let full = if normalized.starts_with(r"\\?\") || normalized.starts_with(r"\??\") {
        normalized
    } else if let Some(rest) = normalized.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else if normalized.as_bytes().get(1) == Some(&b':') {
        format!(r"\\?\{normalized}")
    } else {
        normalized
    };
    std::ffi::OsStr::new(&full)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Checks whether a Windows reparse point carries a name-surrogate tag (bit 29,
/// `IsReparseTagNameSurrogate`, covering `IO_REPARSE_TAG_SYMLINK` and
/// `IO_REPARSE_TAG_MOUNT_POINT`) rather than a non-redirecting tag such as
/// OneDrive cloud placeholders (`IO_REPARSE_TAG_CLOUD_*`), Data Dedup, or WCI.
/// Fails closed (returns `true`) if the reparse tag cannot be read.
#[cfg(windows)]
fn windows_reparse_tag_is_name_surrogate(path: &FsPath) -> bool {
    const IO_REPARSE_TAG_IS_NAME_SURROGATE: u32 = 0x2000_0000;
    let wide = windows_encode_wide_for_api(path);
    let mut data: windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW =
        unsafe { std::mem::zeroed() };
    let handle = unsafe {
        windows_sys::Win32::Storage::FileSystem::FindFirstFileW(wide.as_ptr(), &mut data)
    };
    if handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return true;
    }
    unsafe {
        windows_sys::Win32::Storage::FileSystem::FindClose(handle);
    }
    let tag = data.dwReserved0;
    tag == 0 || (tag & IO_REPARSE_TAG_IS_NAME_SURROGATE) != 0
}

#[cfg(windows)]
pub(crate) fn windows_expand_long_path_no_follow(path: &FsPath) -> std::io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let wide = windows_encode_wide_for_api(path);
    let mut buf = vec![0u16; 512];
    loop {
        let len = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetLongPathNameW(
                wide.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        };
        if len == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if (len as usize) < buf.len() {
            let os = std::ffi::OsString::from_wide(&buf[..len as usize]);
            return Ok(normalize_user_facing_path(&PathBuf::from(os)));
        }
        buf.resize(len as usize + 1, 0);
    }
}

/// Expands NTFS 8.3 short path components along the longest existing prefix
/// WITHOUT following symlinks or junctions (`GetLongPathNameW`), so an 8.3
/// short-name symlink target still matches a watched worktree's canonical long
/// root without opening a canonicalize-follows-fresh-junction TOCTOU window.
/// Fails closed (`None`) on non-NotFound errors.
fn expand_long_path_longest_existing_prefix_no_follow(path: &FsPath) -> Option<PathBuf> {
    #[cfg(not(windows))]
    {
        Some(path.to_path_buf())
    }
    #[cfg(windows)]
    {
        let mut probe = path.to_path_buf();
        let mut remainder = Vec::new();
        loop {
            match windows_expand_long_path_no_follow(&probe) {
                Ok(mut expanded) => {
                    for part in remainder.into_iter().rev() {
                        expanded.push(part);
                    }
                    return Some(normalize_user_facing_path(&expanded));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    let Some(name) = probe.file_name() else {
                        return Some(path.to_path_buf());
                    };
                    remainder.push(name.to_os_string());
                    if !probe.pop() {
                        return Some(path.to_path_buf());
                    }
                }
                Err(_) => return None,
            }
        }
    }
}

fn workspace_path_is_link_or_reparse(path: &FsPath, metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return windows_reparse_tag_is_name_surrogate(path);
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    false
}

pub(super) enum DrainScratchResolution {
    Drop,
    Forward(Vec<(PathBuf, WorkspaceFileChangeKind, EngramWatcherArrival)>),
    GlobalLoss,
}

fn scratch_link_is_confirmed_directory(link_component: &FsPath) -> bool {
    if let Ok(meta) = fs::metadata(link_component) {
        return meta.is_dir();
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if let Ok(sym_meta) = workspace_watch_symlink_metadata(link_component) {
            return sym_meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0;
        }
    }
    false
}

/// Recovers the lexical worktree root for a scratch path so drain can still
/// resolve an unresolved `.tmp/` alias into another watched worktree `B` even
/// if its lexical watch root `A` closed before drain. Prefers the exact ingress
/// root component count (`ingress_root_components`) so a nested `.tmp` segment
/// (e.g. `A/.tmp/outer/.tmp/file` with `outer -> B/src`) never skips `outer`.
pub(super) fn scratch_root_from_path(
    normalized: &FsPath,
    ingress_root_components: u16,
) -> Option<PathBuf> {
    if ingress_root_components > 0 {
        let target = usize::from(ingress_root_components);
        let mut prefix = PathBuf::new();
        let mut components = normalized.components();
        for _ in 0..target {
            prefix.push(components.next()?.as_os_str());
        }
        if components.next() == Some(std::path::Component::Normal(std::ffi::OsStr::new(".tmp")))
            && !prefix.as_os_str().is_empty()
        {
            return Some(prefix);
        }
    }
    let mut prefix = PathBuf::new();
    let mut last_root: Option<PathBuf> = None;
    for component in normalized.components() {
        if component == std::path::Component::Normal(std::ffi::OsStr::new(".tmp"))
            && !prefix.as_os_str().is_empty()
        {
            last_root = Some(prefix.clone());
        }
        prefix.push(component.as_os_str());
    }
    last_root
}

/// Re-inspects an unverified root-level `.tmp/` path at drain time (from
/// `scratch_roots`, `scratch_unresolved_paths`, or `scratch_unresolved_missing`)
/// using the per-batch metadata cache. Resolves recovered directory aliases and
/// direct file symlinks hop-by-hop onto their target paths with independent
/// per-shape arrival timestamps, then checks the live path-scoped retarget log
/// (covering pre-take and post-`take_at` events across `Observe`, `RootScratch`,
/// and `Ignored` roots) so Engram routes fences to the exact target worktree
/// without misattributing retargeted links or falsely fencing unrelated repos.
pub(super) fn resolve_unverified_scratch_at_drain(
    normalized: &FsPath,
    root: &FsPath,
    fact: &WorkspaceDirtyFact,
    roots: &[PathBuf],
    cache: &mut WorkspaceBatchMetadataCache,
    live_pending: Option<&Mutex<WorkspacePendingChanges>>,
) -> DrainScratchResolution {
    let is_subtree = fact.kind == WorkspaceFileChangeKind::Subtree;
    let since_seq = fact.scratch_unresolved_retarget_seq;
    let preserve_leaf_arrival = fact.scratch_preserve_leaf_last.or_else(|| {
        (is_scratch_namespace_event_kind(fact.raw_kind)
            || matches!(
                fact.raw_kind,
                Some(NotifyEventKind::Modify(
                    notify::event::ModifyKind::Metadata(_)
                ))
            ))
        .then_some(fact.last)
    });
    let modify_any_arrival = fact.scratch_modify_any_last.or_else(|| {
        matches!(
            fact.raw_kind,
            Some(NotifyEventKind::Modify(notify::event::ModifyKind::Any))
        )
        .then_some(fact.last)
    });
    let mut data_write_arrival = fact.scratch_data_write_last.or_else(|| {
        matches!(
            fact.raw_kind,
            Some(NotifyEventKind::Modify(notify::event::ModifyKind::Data(_)))
        )
        .then_some(fact.last)
    });
    if preserve_leaf_arrival.is_none()
        && modify_any_arrival.is_none()
        && data_write_arrival.is_none()
    {
        data_write_arrival = Some(fact.last);
    }
    let direct_data_arrival = match (data_write_arrival, modify_any_arrival) {
        (Some(a), Some(b)) => Some(if a.order >= b.order { a } else { b }),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    let probe_leaf = direct_data_arrival.is_some() || is_subtree;
    let mut known_plain_dirs = HashSet::new();
    let mut known_plain_files = HashSet::new();
    let mut newly_confirmed_dirs = Vec::new();
    let mut newly_confirmed_files = Vec::new();
    match inspect_scratch_path_components(
        normalized,
        root,
        probe_leaf,
        &mut known_plain_dirs,
        &mut known_plain_files,
        cache,
        &mut newly_confirmed_dirs,
        &mut newly_confirmed_files,
    ) {
        ScratchPathInspection::ConfirmedPlain => {
            if fact.scratch_from_access_error {
                let include_leaf = direct_data_arrival.is_some();
                if fact.scratch_leaf_modify_any_retargeted
                    || live_pending.is_some_and(|pending| {
                        pending
                            .lock()
                            .expect("workspace pending mutex poisoned")
                            .scratch_retarget_log
                            .any_on_unverified_access_error_path_since(
                                normalized,
                                since_seq,
                                fact.scratch_failed_component_depth,
                                include_leaf,
                            )
                    })
                {
                    return DrainScratchResolution::GlobalLoss;
                }
            }
            DrainScratchResolution::Drop
        }
        ScratchPathInspection::MissingIntermediate { .. } => {
            if fact.scratch_from_access_error {
                let include_leaf = direct_data_arrival.is_some();
                if fact.scratch_leaf_modify_any_retargeted
                    || live_pending.is_some_and(|pending| {
                        pending
                            .lock()
                            .expect("workspace pending mutex poisoned")
                            .scratch_retarget_log
                            .any_on_unverified_access_error_path_since(
                                normalized,
                                since_seq,
                                fact.scratch_failed_component_depth,
                                include_leaf,
                            )
                    })
                {
                    return DrainScratchResolution::GlobalLoss;
                }
            }
            // Intermediate directory is still `NotFound` at drain: forward the
            // lexical path so Engram resolves the longest existing prefix
            // (exempting ordinary deleted plain `.tmp/` subdirs while preserving
            // fail-closed routing when an ancestor alias remains).
            DrainScratchResolution::Forward(vec![(normalized.to_path_buf(), fact.kind, fact.last)])
        }
        ScratchPathInspection::AccessOrIoError { .. } => {
            // Persistent non-NotFound access/I/O failure at drain on an
            // intermediate component or data-written leaf: cannot prove target
            // root (`A` vs `B`) and forwarding lexical `.tmp/` would be exempted
            // by Engram, so fail closed across open checks.
            DrainScratchResolution::GlobalLoss
        }
        ScratchPathInspection::ConfirmedLink {
            link_component,
            tail,
        } => {
            if fact.scratch_ancestor_retargeted
                || (tail.is_empty() && fact.scratch_leaf_modify_any_retargeted)
            {
                // An ancestor or direct file link (`Modify(Any)`) was already
                // marked retargeted before `take_at`: settle via observation
                // loss instead of attributing the earlier write to a replacement.
                return DrainScratchResolution::GlobalLoss;
            }
            if tail.is_empty() {
                if live_pending.is_some_and(|pending| {
                    let guard = pending.lock().expect("workspace pending mutex poisoned");
                    guard
                        .scratch_retarget_log
                        .any_namespace_on_path_or_ancestors_since(&link_component, since_seq, false)
                        || ((direct_data_arrival.is_some() || is_subtree)
                            && guard
                                .scratch_retarget_log
                                .has_any_since(&link_component, since_seq))
                }) {
                    return DrainScratchResolution::GlobalLoss;
                }
                if is_subtree {
                    if fact.namespace_event {
                        // A namespace event (such as a rename retargeting the
                        // link from A to B) arrived on the collapsed link node
                        // in the same batch: keep lexical path and rely on the
                        // `scratch_overflow` diagnostic rather than
                        // misattributing earlier descendant writes to target B.
                        return DrainScratchResolution::Forward(vec![(
                            normalized.to_path_buf(),
                            fact.kind,
                            fact.last,
                        )]);
                    }
                } else if direct_data_arrival.is_none()
                    || scratch_link_is_confirmed_directory(&link_component)
                {
                    // Link-node-only namespace or confirmed directory-link
                    // attribute activity does not write into the destination
                    // directory.
                    return DrainScratchResolution::Drop;
                }
            }
            let mut mode_arrivals = Vec::<(bool, EngramWatcherArrival)>::with_capacity(3);
            if tail.is_empty() {
                mode_arrivals.push((false, direct_data_arrival.unwrap_or(fact.last)));
            } else {
                if let Some(arr) = preserve_leaf_arrival {
                    mode_arrivals.push((true, arr));
                }
                if let Some(arr) = modify_any_arrival {
                    let preserve_nested = workspace_watch_symlink_metadata(normalized)
                        .is_ok_and(|meta| workspace_path_is_link_or_reparse(normalized, &meta))
                        && fs::metadata(normalized).map_or(true, |meta| meta.is_dir());
                    mode_arrivals.push((preserve_nested, arr));
                }
                if let Some(arr) = data_write_arrival {
                    mode_arrivals.push((false, arr));
                }
            }
            let mut resolved_modes = Vec::<(PathBuf, EngramWatcherArrival)>::with_capacity(3);
            let mut all_visited_intermediate = Vec::<PathBuf>::new();
            let mut all_visited_plain_leaves = Vec::<PathBuf>::new();
            for (preserve_leaf, arrival) in mode_arrivals {
                let Some(chain) = resolve_scratch_alias_chain(
                    root,
                    &link_component,
                    &tail,
                    preserve_leaf,
                    roots,
                    cache,
                ) else {
                    return DrainScratchResolution::GlobalLoss;
                };
                all_visited_intermediate.extend(chain.visited_intermediate_paths);
                all_visited_plain_leaves.extend(chain.visited_plain_leaf_paths);
                resolved_modes.push((chain.resolved_target, arrival));
            }
            // Check the live path-scoped retarget log AFTER completing all
            // filesystem resolution (with zero filesystem I/O while `pending`
            // is locked): every intermediate/link path checks BOTH namespace
            // and `Modify(Any)` (catching mid-walk in-place junction conversion
            // via Windows `FSCTL_SET_REPARSE_POINT`), while non-link final file
            // leaves check namespace events only (avoiding false GlobalLoss on
            // ordinary repeated `WriteFile` `Modify(Any)` to the same file).
            if live_pending.is_some_and(|pending| {
                let guard = pending.lock().expect("workspace pending mutex poisoned");
                all_visited_intermediate
                    .iter()
                    .any(|p| guard.scratch_retarget_log.has_any_since(p, since_seq))
                    || all_visited_plain_leaves
                        .iter()
                        .any(|p| guard.scratch_retarget_log.has_namespace_since(p, since_seq))
            }) {
                return DrainScratchResolution::GlobalLoss;
            }
            let mut out = Vec::<(PathBuf, WorkspaceFileChangeKind, EngramWatcherArrival)>::new();
            for (resolved_target, arrival) in resolved_modes {
                if !roots.iter().any(|known| resolved_target.starts_with(known)) {
                    continue;
                }
                // Only drop resolved alias targets that stay inside root-level
                // `.tmp` scratch. Resolved targets under hard-ignored directory
                // names such as `src/dist/lib.rs` can still be Git-tracked
                // source files and must reach Engram's interference fence while
                // keeping UI SSE and `git check-ignore` suppressed.
                if matches!(
                    workspace_file_event_classification(&resolved_target, roots, &[]),
                    WorkspaceEventClass::RootScratch(_)
                ) {
                    continue;
                }
                if let Some((_, _, existing_arr)) = out
                    .iter_mut()
                    .find(|(existing, _, _)| existing == &resolved_target)
                {
                    if arrival.order > existing_arr.order {
                        *existing_arr = arrival;
                    }
                } else {
                    out.push((resolved_target, fact.kind, arrival));
                }
            }
            if out.is_empty() {
                DrainScratchResolution::Drop
            } else {
                DrainScratchResolution::Forward(out)
            }
        }
    }
}

enum ScratchPathInspection {
    ConfirmedLink {
        link_component: PathBuf,
        tail: Vec<std::ffi::OsString>,
    },
    ConfirmedPlain,
    /// An intermediate component returned `NotFound` / `NotADirectory`.
    MissingIntermediate {
        missing_component: PathBuf,
    },
    /// An intermediate component or data-written leaf failed with a non-NotFound
    /// error (e.g. `PermissionDenied` or Windows sharing violation).
    AccessOrIoError {
        failed_component: PathBuf,
    },
}

fn is_scratch_direct_data_write(raw_kind: Option<NotifyEventKind>) -> bool {
    matches!(
        raw_kind,
        Some(NotifyEventKind::Modify(
            notify::event::ModifyKind::Data(_) | notify::event::ModifyKind::Any
        ))
    )
}

fn scratch_alias_should_preserve_leaf(
    full_path: &FsPath,
    tail: &[std::ffi::OsString],
    raw_kind: Option<NotifyEventKind>,
) -> bool {
    !tail.is_empty()
        && (is_scratch_namespace_event_kind(raw_kind)
            || matches!(
                raw_kind,
                Some(NotifyEventKind::Modify(
                    notify::event::ModifyKind::Metadata(_)
                ))
            )
            || (matches!(
                raw_kind,
                Some(NotifyEventKind::Modify(notify::event::ModifyKind::Any))
            ) && workspace_watch_symlink_metadata(full_path)
                .is_ok_and(|meta| workspace_path_is_link_or_reparse(full_path, &meta))
                && fs::metadata(full_path).map_or(true, |meta| meta.is_dir())))
}

/// Inspects components of `path` beneath `root`, skipping directory prefixes
/// already in `known_plain_dirs` and plain leaves already in `known_plain_files`
/// (both by exact native `PathBuf` so case-sensitive volumes never alias
/// distinct spellings). Records newly confirmed plain directory prefixes and
/// plain leaves in separate vectors so leaf churn never starves directory
/// capacity. Distinguishes confirmed-plain paths from missing intermediates and
/// non-NotFound access/I/O failures.
#[allow(clippy::too_many_arguments)]
fn inspect_scratch_path_components(
    path: &FsPath,
    root: &FsPath,
    probe_leaf: bool,
    known_plain_dirs: &mut HashSet<PathBuf>,
    known_plain_files: &mut HashSet<PathBuf>,
    cache: &mut WorkspaceBatchMetadataCache,
    newly_confirmed_dirs: &mut Vec<PathBuf>,
    newly_confirmed_files: &mut Vec<PathBuf>,
) -> ScratchPathInspection {
    let normalized = normalize_user_facing_path(path);
    let Ok(relative) = normalized.strip_prefix(root) else {
        return ScratchPathInspection::MissingIntermediate {
            missing_component: normalized,
        };
    };
    let components: Vec<std::ffi::OsString> = relative
        .components()
        .map(|component| component.as_os_str().to_os_string())
        .collect();
    if components.is_empty() {
        return ScratchPathInspection::MissingIntermediate {
            missing_component: normalized,
        };
    }
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        current.push(component);
        let is_last = index + 1 == components.len();
        if !is_last {
            if known_plain_dirs.contains(&current) {
                continue;
            }
            match cache.scratch_component_status(&current, false) {
                ScratchComponentMetadata::ConfirmedLink => {
                    return ScratchPathInspection::ConfirmedLink {
                        link_component: current,
                        tail: components[index + 1..].to_vec(),
                    };
                }
                ScratchComponentMetadata::ConfirmedPlainDir => {
                    if known_plain_dirs.insert(current.clone()) {
                        newly_confirmed_dirs.push(current.clone());
                    }
                }
                ScratchComponentMetadata::ConfirmedPlainNonDir => {
                    // A confirmed plain regular file (non-link, non-reparse,
                    // non-dir) at an intermediate component cannot be traversed
                    // into a symlink/junction descendant; stop here rather than
                    // probing below it and hitting `ENOTDIR`/`NotADirectory`.
                    return ScratchPathInspection::ConfirmedPlain;
                }
                ScratchComponentMetadata::Missing => {
                    return ScratchPathInspection::MissingIntermediate {
                        missing_component: current,
                    };
                }
                ScratchComponentMetadata::AccessOrIoError => {
                    return ScratchPathInspection::AccessOrIoError {
                        failed_component: current,
                    };
                }
            }
        } else {
            if !probe_leaf || known_plain_files.contains(&current) {
                return ScratchPathInspection::ConfirmedPlain;
            }
            match cache.scratch_component_status(&current, true) {
                ScratchComponentMetadata::ConfirmedLink => {
                    return ScratchPathInspection::ConfirmedLink {
                        link_component: current,
                        tail: Vec::new(),
                    };
                }
                ScratchComponentMetadata::ConfirmedPlainDir => {
                    if known_plain_dirs.insert(current.clone()) {
                        newly_confirmed_dirs.push(current.clone());
                    }
                }
                ScratchComponentMetadata::ConfirmedPlainNonDir => {
                    if known_plain_files.insert(current.clone()) {
                        newly_confirmed_files.push(current.clone());
                    }
                }
                ScratchComponentMetadata::Missing => {
                    // Truly absent (`NotFound` / `NotADirectory`) leaf under
                    // confirmed-plain intermediate dirs cannot be an existing
                    // file symlink.
                }
                ScratchComponentMetadata::AccessOrIoError => {
                    // `PermissionDenied` or sharing error on a data-written
                    // leaf is not proof that the leaf is plain; preserve it for
                    // drain re-inspection outside `scratch_roots`.
                    return ScratchPathInspection::AccessOrIoError {
                        failed_component: current,
                    };
                }
            }
        }
    }
    ScratchPathInspection::ConfirmedPlain
}

fn normalize_read_link_target(raw_target: PathBuf) -> PathBuf {
    let raw = raw_target.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\??\") {
        PathBuf::from(stripped)
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        raw_target
    }
}

enum ScratchWalkComponent {
    Normal(std::ffi::OsString),
    ParentDir,
}

struct ResolvedScratchChain {
    resolved_target: PathBuf,
    visited_intermediate_paths: Vec<PathBuf>,
    visited_plain_leaf_paths: Vec<PathBuf>,
}

fn reanchor_path_to_watch_root(normalized: &FsPath, roots: &[PathBuf]) -> PathBuf {
    let target_key = engram_path_key(normalized);
    let Some(best_root) = roots
        .iter()
        .filter(|root| {
            let root_key = engram_path_key(root);
            !root_key.is_empty()
                && (target_key == root_key
                    || target_key
                        .strip_prefix(&root_key)
                        .is_some_and(|rest| rest.starts_with('/')))
        })
        .max_by_key(|root| root.components().count())
    else {
        return normalized.to_path_buf();
    };
    let root_components = best_root.components().count();
    let mut reanchored = best_root.clone();
    for comp in normalized.components().skip(root_components) {
        reanchored.push(comp.as_os_str());
    }
    if engram_path_key(&reanchored) == target_key {
        reanchored
    } else {
        normalized.to_path_buf()
    }
}

#[cfg(windows)]
fn is_windows_83_tilde_name(name: Option<&std::ffi::OsStr>) -> bool {
    let Some(raw) = name else {
        return false;
    };
    let Some(text) = raw.to_str() else {
        // Non-UTF-8 native Windows component cannot be safely ruled out as an
        // 8.3 short spelling; fail closed.
        return true;
    };
    let stem = text.split('.').next().unwrap_or(text);
    let Some((prefix, digits)) = stem.rsplit_once('~') else {
        return false;
    };
    !prefix.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Resolves a confirmed `.tmp/` symlink/junction and its `tail` hop-by-hop
/// purely from walked `symlink_metadata` + `read_link` (never calling
/// `fs::canonicalize`, so a component converted to a fresh junction after being
/// probed plain can never be followed unlogged). Records every visited
/// intermediate/leaf path (`visited_all_paths`) and every traversed symlink or
/// reparse hop (`visited_link_paths`, under both resolved and lexical
/// spellings) so drain can check the path-scoped retarget log without holding
/// the pending mutex during filesystem I/O. Skips metadata probing of the final
/// leaf when `preserve_leaf` is true so an inaccessible leaf under a recovered
/// outer alias still attributes cleanly to the resolved parent root.
fn resolve_scratch_alias_chain(
    root: &FsPath,
    link_component: &FsPath,
    tail: &[std::ffi::OsString],
    preserve_leaf: bool,
    roots: &[PathBuf],
    cache: &mut WorkspaceBatchMetadataCache,
) -> Option<ResolvedScratchChain> {
    const MAX_SYMLINK_HOPS: usize = 40;
    let mut visited_intermediate_paths = Vec::new();
    let mut visited_plain_leaf_paths = Vec::new();
    let mut anc = link_component.parent();
    while let Some(dir) = anc {
        if !dir.as_os_str().is_empty() {
            visited_intermediate_paths.push(dir.to_path_buf());
        }
        anc = dir.parent();
    }
    let preserve_final_leaf = preserve_leaf && !tail.is_empty();
    let mut lexical_prefix = link_component.to_path_buf();
    for (idx, part) in tail.iter().enumerate() {
        lexical_prefix.push(part);
        let is_last_tail = idx + 1 == tail.len();
        if is_last_tail {
            if !preserve_final_leaf {
                visited_plain_leaf_paths.push(lexical_prefix.clone());
            }
        } else {
            visited_intermediate_paths.push(lexical_prefix.clone());
        }
    }
    // Start the initial walk from `root` (skipping ancestors above the watched
    // root, which were never part of the alias decision) when `link_component`
    // lives beneath `root`.
    let mut resolved = PathBuf::new();
    let mut pending = VecDeque::<(ScratchWalkComponent, Option<usize>)>::new();
    if let Ok(rel_under_root) = link_component.strip_prefix(root) {
        resolved = root.to_path_buf();
        for component in rel_under_root.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    pending.push_back((ScratchWalkComponent::ParentDir, None));
                }
                std::path::Component::Normal(n) => {
                    pending.push_back((ScratchWalkComponent::Normal(n.to_os_string()), None));
                }
                std::path::Component::Prefix(_) | std::path::Component::RootDir => {}
            }
        }
    } else {
        for component in link_component.components() {
            match component {
                std::path::Component::Prefix(p) => resolved.push(p.as_os_str()),
                std::path::Component::RootDir => resolved.push(component.as_os_str()),
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    pending.push_back((ScratchWalkComponent::ParentDir, None));
                }
                std::path::Component::Normal(n) => {
                    pending.push_back((ScratchWalkComponent::Normal(n.to_os_string()), None));
                }
            }
        }
    }
    for (idx, part) in tail.iter().enumerate() {
        pending.push_back((ScratchWalkComponent::Normal(part.clone()), Some(idx)));
    }
    let mut hops = 0usize;
    let mut missing_tail = false;
    while let Some((comp, tail_idx)) = pending.pop_front() {
        let is_final_component = pending.is_empty();
        let preserve_this = is_final_component && preserve_final_leaf;
        match comp {
            ScratchWalkComponent::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
                continue;
            }
            ScratchWalkComponent::Normal(name) => {
                resolved.push(name);
            }
        }
        if preserve_this {
            continue;
        }
        if !is_final_component {
            visited_intermediate_paths.push(resolved.clone());
        } else {
            visited_plain_leaf_paths.push(resolved.clone());
        }
        if missing_tail {
            continue;
        }
        match cache.scratch_component_status(&resolved, is_final_component) {
            ScratchComponentMetadata::ConfirmedLink => {
                visited_intermediate_paths.push(resolved.clone());
                // Capture the no-follow long spelling of every traversed hop
                // (and its ancestors) BEFORE following `read_link`, so an
                // intermediate NTFS 8.3 short-path hop like `B(short)/src/bridge`
                // retargeted via `B(long)/src/bridge` still matches `scratch_retarget_log`.
                let expanded_hop = expand_long_path_longest_existing_prefix_no_follow(&resolved)?;
                if engram_path_key(&expanded_hop) != engram_path_key(&resolved) {
                    let mut prefix = PathBuf::new();
                    for comp in expanded_hop.components() {
                        prefix.push(comp.as_os_str());
                        if !prefix.as_os_str().is_empty() {
                            visited_intermediate_paths.push(prefix.clone());
                        }
                    }
                }
                if let Some(idx) = tail_idx {
                    let mut lex = link_component.to_path_buf();
                    for part in &tail[..=idx] {
                        lex.push(part);
                    }
                    visited_intermediate_paths.push(lex);
                }
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return None;
                }
                let raw_target = fs::read_link(&resolved).ok()?;
                let target = normalize_read_link_target(raw_target);
                let mut prefix_root = PathBuf::new();
                let mut rest = Vec::new();
                let mut has_prefix = false;
                let mut has_root = false;
                for component in target.components() {
                    match component {
                        std::path::Component::Prefix(p) => {
                            has_prefix = true;
                            prefix_root.push(p.as_os_str());
                        }
                        std::path::Component::RootDir => {
                            has_root = true;
                            prefix_root.push(component.as_os_str());
                        }
                        std::path::Component::CurDir => {}
                        std::path::Component::ParentDir => {
                            rest.push(ScratchWalkComponent::ParentDir);
                        }
                        std::path::Component::Normal(n) => {
                            rest.push(ScratchWalkComponent::Normal(n.to_os_string()));
                        }
                    }
                }
                if has_prefix {
                    resolved = prefix_root;
                } else if has_root {
                    let mut next_resolved = PathBuf::new();
                    if let Some(std::path::Component::Prefix(p)) = resolved.components().next() {
                        next_resolved.push(p.as_os_str());
                    }
                    next_resolved.push(prefix_root);
                    resolved = next_resolved;
                } else if !resolved.pop() {
                    return None;
                }
                for item in rest.into_iter().rev() {
                    pending.push_front((item, None));
                }
            }
            ScratchComponentMetadata::ConfirmedPlainDir
            | ScratchComponentMetadata::ConfirmedPlainNonDir => {}
            ScratchComponentMetadata::Missing => {
                #[cfg(windows)]
                if !is_final_component || is_windows_83_tilde_name(resolved.file_name()) {
                    // An intermediate component along a recovered symlink target
                    // vanished on disk (or a missing leaf itself uses an NTFS
                    // 8.3 tilde short spelling): `GetLongPathNameW` can no
                    // longer map a removed short-name component back to the
                    // long spelling under which `Remove` arrived, so fail
                    // closed via GlobalLoss.
                    return None;
                }
                missing_tail = true;
            }
            ScratchComponentMetadata::AccessOrIoError => {
                return None;
            }
        }
    }
    let normalized_resolved = normalize_user_facing_path(&resolved);
    if normalized_resolved
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return None;
    }
    // On Windows, expand any NTFS 8.3 short path components along the longest
    // existing prefix WITHOUT following symlinks/junctions (`GetLongPathNameW`).
    // In `preserve_final_leaf` mode, expand only the parent so an inaccessible
    // leaf is never probed.
    let expanded_resolved = if preserve_final_leaf {
        let leaf = normalized_resolved.file_name()?.to_os_string();
        let parent = normalized_resolved.parent()?;
        let mut expanded_parent = expand_long_path_longest_existing_prefix_no_follow(parent)?;
        expanded_parent.push(leaf);
        normalize_user_facing_path(&expanded_parent)
    } else {
        expand_long_path_longest_existing_prefix_no_follow(&normalized_resolved)?
    };
    if engram_path_key(&expanded_resolved) != engram_path_key(&normalized_resolved) {
        // Also record the expanded long-name prefixes so any retarget delivered
        // under the long spelling matches `scratch_retarget_log`.
        let mut prefix = PathBuf::new();
        let comps: Vec<_> = expanded_resolved.components().collect();
        let total = comps.len();
        for (idx, comp) in comps.into_iter().enumerate() {
            prefix.push(comp.as_os_str());
            let is_leaf = idx + 1 == total;
            if is_leaf {
                if !preserve_final_leaf {
                    visited_plain_leaf_paths.push(prefix.clone());
                }
            } else if !prefix.as_os_str().is_empty() {
                visited_intermediate_paths.push(prefix.clone());
            }
        }
    }
    let resolved_target = reanchor_path_to_watch_root(&expanded_resolved, roots);
    Some(ResolvedScratchChain {
        resolved_target,
        visited_intermediate_paths,
        visited_plain_leaf_paths,
    })
}

/// Resolves a confirmed `.tmp/` symlink/junction immediately at delivery time
/// so subsequent link retargeting before drain cannot misattribute or miss the
/// original target. When `preserve_leaf` is true (namespace events beneath an
/// outer alias, such as creating `A/src/child -> B/file` via `.tmp/outer/child`),
/// resolves the parent directory and appends the leaf name verbatim without
/// following a symlink at the leaf itself.
fn resolve_scratch_alias_target(
    full_path: &FsPath,
    link_component: &FsPath,
    tail: &[std::ffi::OsString],
    preserve_leaf: bool,
) -> Option<PathBuf> {
    let (resolve_tail, preserved_leaf) = if preserve_leaf && !tail.is_empty() {
        (&tail[..tail.len() - 1], Some(&tail[tail.len() - 1]))
    } else {
        (tail, None)
    };
    if preserved_leaf.is_none() {
        if let Ok(resolved) = fs::canonicalize(full_path) {
            return Some(normalize_user_facing_path(&resolved));
        }
    }
    for prefix_len in (0..=resolve_tail.len()).rev() {
        let mut candidate = link_component.to_path_buf();
        for part in &resolve_tail[..prefix_len] {
            candidate.push(part);
        }
        if let Ok(resolved) = fs::canonicalize(&candidate) {
            let mut joined = normalize_user_facing_path(&resolved);
            for part in &resolve_tail[prefix_len..] {
                joined.push(part);
            }
            if let Some(leaf) = preserved_leaf {
                joined.push(leaf);
            }
            let normalized = normalize_user_facing_path(&joined);
            if !normalized
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            {
                return Some(normalized);
            }
        }
    }
    let link_target = normalize_read_link_target(fs::read_link(link_component).ok()?);
    let raw_target = if link_target.is_absolute() {
        link_target
    } else {
        link_component.parent()?.join(link_target)
    };
    let mut resolved = normalize_user_facing_path(&raw_target);
    let mut remainder = Vec::new();
    let mut probe = resolved.clone();
    loop {
        if let Ok(canon) = fs::canonicalize(&probe) {
            let mut joined = normalize_user_facing_path(&canon);
            for part in remainder.into_iter().rev() {
                joined.push(part);
            }
            resolved = joined;
            break;
        }
        let Some(name) = probe.file_name() else {
            break;
        };
        remainder.push(name.to_os_string());
        if !probe.pop() {
            break;
        }
    }
    for part in resolve_tail {
        resolved.push(part);
    }
    if let Some(leaf) = preserved_leaf {
        resolved.push(leaf);
    }
    let normalized = normalize_user_facing_path(&resolved);
    if normalized
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return None;
    }
    Some(normalized)
}

/// Ingests one `notify` event into `pending` without performing filesystem I/O
/// while the pending mutex is locked. For active-check root-level `.tmp/`
/// events, classifies each delivered path at delivery time outside the mutex
/// using separate bounded per-drain-window plain-directory and plain-file memos:
/// - Paths whose non-leaf directories (and leaf for data writes) are already
///   confirmed plain in this drain window take an in-memory fast path with zero
///   filesystem syscalls and no second mutex lock.
/// - Confirmed symlink/junction writes are canonicalized immediately onto their
///   resolved target inside a watched root (outside ignored/scratch dirs; for
///   namespace events beneath an outer alias, the parent is resolved while
///   preserving the leaf name) and stored in `scratch_confirmed_aliases` (or
///   `scratch_confirmed_alias_overflow_roots` keyed on the resolved target's
///   watched root).
/// - Link-node-only namespace/metadata/directory-attribute events (`tail.is_empty()`)
///   remain lexical and never falsely fence the destination directory.
/// - Confirmed plain `.tmp/` paths enter `scratch_roots` with
///   `scratch_plain_verified = true`; indeterminate intermediate probe failures
///   enter `scratch_roots` with `scratch_plain_verified = false` so drain still
///   runs its fail-closed `workspace_scratch_path_may_alias_cached` check.
pub(crate) fn ingest_workspace_notify_event(
    pending: &Mutex<WorkspacePendingChanges>,
    result: notify::Result<NotifyEvent>,
    arrival: EngramWatcherArrival,
    now: std::time::Instant,
) -> (bool, bool) {
    let observation = result.as_ref().ok().map(WorkspaceWatchObservation::capture);
    ingest_workspace_notify_event_observed(pending, result, arrival, now, observation)
}

pub(crate) fn ingest_workspace_notify_event_observed(
    pending: &Mutex<WorkspacePendingChanges>,
    result: notify::Result<NotifyEvent>,
    arrival: EngramWatcherArrival,
    now: std::time::Instant,
    observation: Option<WorkspaceWatchObservation>,
) -> (bool, bool) {
    let (
        log_error,
        has_pending,
        need_probe,
        mut known_plain_dirs,
        mut known_plain_files,
        all_watch_roots,
        snapshot_gen,
    ) = {
        let mut pending = pending.lock().expect("workspace pending mutex poisoned");
        let log_error = result.is_err() && pending.error_log_due(now);
        let delivered_scratch = pending.ingest_observed(result, arrival, now, observation, true);
        if delivered_scratch.is_empty() {
            return (log_error, pending.oldest.is_some());
        }
        let snapshot_gen = pending.scratch_plain_prefix_generation;
        let mut need_probe = Vec::with_capacity(delivered_scratch.len());
        let mut known_plain_dirs = HashSet::<PathBuf>::new();
        let mut known_plain_files = HashSet::<PathBuf>::new();
        for entry in delivered_scratch {
            let probe_leaf = is_scratch_direct_data_write(entry.fact.raw_kind);
            if let Ok(relative) = entry.path.strip_prefix(&entry.watched_root) {
                let components: Vec<_> = relative.components().collect();
                if components.len() >= 2 {
                    let mut current = entry.watched_root.clone();
                    let dir_count = components.len() - 1;
                    let mut dir_hits = 0usize;
                    for component in components.iter().take(dir_count) {
                        current.push(component);
                        if pending.scratch_plain_prefix_contains(&current) {
                            dir_hits += 1;
                            known_plain_dirs.insert(current.clone());
                        }
                    }
                    let leaf_known_plain =
                        !probe_leaf || pending.scratch_plain_file_contains(&entry.path);
                    if dir_hits == dir_count && leaf_known_plain {
                        let mut plain_fact = entry.fact;
                        plain_fact.scratch_plain_verified = true;
                        pending.insert_scratch(entry.watched_root, &entry.path, plain_fact, now);
                        continue;
                    }
                    if leaf_known_plain && probe_leaf {
                        known_plain_files.insert(entry.path.clone());
                    }
                }
            }
            need_probe.push(entry);
        }
        let has_pending = pending.oldest.is_some();
        if need_probe.is_empty() {
            return (log_error, has_pending);
        }
        let all_watch_roots = pending.all_watch_roots_snapshot();
        (
            log_error,
            has_pending,
            need_probe,
            known_plain_dirs,
            known_plain_files,
            all_watch_roots,
            snapshot_gen,
        )
    };
    let mut cache = WorkspaceBatchMetadataCache::default();
    let mut confirmed_aliases = Vec::new();
    let mut unresolved_scratch = Vec::new();
    let mut missing_intermediate_scratch = Vec::new();
    let mut plain_scratch = Vec::new();
    let mut newly_confirmed_dirs = Vec::<PathBuf>::new();
    let mut newly_confirmed_files = Vec::<PathBuf>::new();
    for entry in need_probe {
        let probe_leaf = is_scratch_direct_data_write(entry.fact.raw_kind);
        let (link_component, tail) = match inspect_scratch_path_components(
            &entry.path,
            &entry.watched_root,
            probe_leaf,
            &mut known_plain_dirs,
            &mut known_plain_files,
            &mut cache,
            &mut newly_confirmed_dirs,
            &mut newly_confirmed_files,
        ) {
            ScratchPathInspection::ConfirmedLink {
                link_component,
                tail,
            } => (link_component, tail),
            ScratchPathInspection::ConfirmedPlain => {
                let mut plain_fact = entry.fact;
                plain_fact.scratch_plain_verified = true;
                plain_scratch.push((entry.watched_root, entry.path, plain_fact));
                continue;
            }
            ScratchPathInspection::MissingIntermediate { missing_component } => {
                // Keep in `scratch_roots` (unverified) so vanished plain `.tmp/`
                // bursts still collapse onto `<worktree>/.tmp` cleanly without
                // falsely triggering global observation loss, AND retain an
                // exact rescue copy in `scratch_unresolved_missing` (with
                // first-missing-ancestor overflow verification at drain).
                missing_intermediate_scratch.push((
                    missing_component,
                    entry.path.clone(),
                    entry.fact,
                ));
                plain_scratch.push((entry.watched_root, entry.path, entry.fact));
                continue;
            }
            ScratchPathInspection::AccessOrIoError { failed_component } => {
                // Preserve exact path outside `scratch_roots` (never
                // ancestor-compacted) so plain `.tmp/` collapses cannot drop a
                // transiently inaccessible alias or file symlink before drain.
                let mut err_fact = entry.fact;
                err_fact.scratch_failed_component_depth =
                    failed_component.components().count().min(u16::MAX as usize) as u16;
                unresolved_scratch.push((entry.path, err_fact));
                continue;
            }
        };
        if tail.is_empty() {
            // Keep link-node namespace and confirmed directory-link attribute
            // activity lexical: creating, removing, renaming, or updating
            // attributes on a directory symlink/junction itself does not modify
            // files inside its destination directory. For a direct file symlink
            // whose target temporarily vanished (`fs::metadata` fails), do NOT
            // discard it as a directory — fall through to `resolve_scratch_alias_target`'s
            // `read_link` fallback so the target file is still fenced.
            if !probe_leaf || scratch_link_is_confirmed_directory(&link_component) {
                continue;
            }
        }
        // When the path already traversed an outer alias (`!tail.is_empty()`),
        // preserve the leaf entry in its resolved parent directory for:
        // - explicit namespace events (`Create`, `Remove`, `Modify(Name)`, `Any`, `Other`),
        // - explicit metadata events (`Modify(Metadata(_))`), and
        // - Windows `Modify(Any)` on a nested directory symlink/junction (such
        //   as in-place `FSCTL_SET_REPARSE_POINT` retargeting `A/src/child -> B/src`),
        // so changes to `A`'s directory entry fence `A` instead of following the
        // nested link into `B` or dropping when it points outside watched roots.
        let preserve_leaf =
            scratch_alias_should_preserve_leaf(&entry.path, &tail, entry.fact.raw_kind);
        let Some(resolved_target) =
            resolve_scratch_alias_target(&entry.path, &link_component, &tail, preserve_leaf)
        else {
            let mut err_fact = entry.fact;
            err_fact.scratch_failed_component_depth =
                link_component.components().count().min(u16::MAX as usize) as u16;
            unresolved_scratch.push((entry.path, err_fact));
            continue;
        };
        let Some(target_root) = all_watch_roots
            .iter()
            .filter(|root| resolved_target.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
        else {
            continue;
        };
        // Only drop resolved alias targets that stay inside root-level `.tmp`
        // scratch. Resolved targets under hard-ignored build directory names
        // (such as `src/dist/lib.rs`) can still be Git-tracked source files and
        // must fence open Engram checks while UI SSE remains suppressed.
        if matches!(
            workspace_file_event_classification(&resolved_target, &all_watch_roots, &[]),
            WorkspaceEventClass::RootScratch(_)
        ) {
            continue;
        }
        let mut resolved_fact = entry.fact;
        resolved_fact.scratch_resolved_target = true;
        confirmed_aliases.push((target_root, resolved_target, resolved_fact));
    }
    if confirmed_aliases.is_empty()
        && unresolved_scratch.is_empty()
        && missing_intermediate_scratch.is_empty()
        && plain_scratch.is_empty()
        && newly_confirmed_dirs.is_empty()
        && newly_confirmed_files.is_empty()
    {
        return (log_error, has_pending);
    }
    let mut pending = pending.lock().expect("workspace pending mutex poisoned");
    if !newly_confirmed_dirs.is_empty() || !newly_confirmed_files.is_empty() {
        pending.record_scratch_plain_entries(
            newly_confirmed_dirs,
            newly_confirmed_files,
            snapshot_gen,
        );
    }
    for (watched_root, path, fact) in plain_scratch {
        pending.insert_scratch(watched_root, &path, fact, now);
    }
    if !missing_intermediate_scratch.is_empty() {
        pending.record_missing_intermediate_scratch_paths(missing_intermediate_scratch, now);
    }
    if !unresolved_scratch.is_empty() {
        pending.record_unresolved_scratch_paths(unresolved_scratch, now);
    }
    if !confirmed_aliases.is_empty() {
        pending.record_confirmed_scratch_aliases(confirmed_aliases, now);
    }
    let has_pending = pending.oldest.is_some();
    (log_error, has_pending)
}
