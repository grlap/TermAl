// Workspace file-watcher — filesystem notifications from `notify` translated
// into `WorkspaceFileChangeEvent`s and fanned out via `workspace_file_changes`
// SSE events so the UI's diff / source / git / file-tree panels can refresh
// only the touched scopes.
//
// Covers: watcher thread (`run_workspace_file_watcher`), watched-root
// reconciliation (`WatchPlan`), scope collection
// from projects + sessions (`collect_workspace_file_watch_scopes`),
// root-path canonicalization, nested-root pruning, notify-event translation,
// change-kind coalescing (delete+create → Modified), and ignored-path filtering
// below the deepest selected root, preserving notifications that cover a root
// even when it lies below another root's `.git/`, `target/`, `.tmp/`, etc.
//
// Extracted from state.rs into its own module so state.rs
// stays focused on the core state model.
//
// Children:
// - observation: drains a coalesced watcher batch: classifies and filters
//   its changes and hands what is left to turn attribution and to the
//   bounded UI publication;
// - registrations: owns the installed directories, detects lost watches
//   and retries registration without scanning sessions;
// - pending: the callback-owned dirty paths, one component trie shared by
//   every scope, where overflow widens a notification, and the live watch
//   roots;
// - ignore: asks Git which of the supplied notification paths are ignored,
//   batched per workdir, and filters a publication by the answer.
//
use crate::api::file_metadata_mtime_ms;
use crate::api::{WorkspaceFileChangeEvent, WorkspaceFileChangeKind};
use crate::paths::normalize_user_facing_path;
use crate::state::AppState;
use crate::turns::LOCAL_REMOTE_ID;
#[cfg(not(test))]
use notify::{Config as NotifyConfig, RecommendedWatcher, RecursiveMode, Watcher};
use notify::{Event as NotifyEvent, EventKind as NotifyEventKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path as FsPath, PathBuf};
#[cfg(not(test))]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod observation;
mod pending;
mod registrations;
pub(crate) use pending::*;
mod ignore;
pub(crate) use ignore::*;

// Display/transport limits are independent of the pending generation's
// storage budget.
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

const WATCH_BACKSTOP: Duration = Duration::from_secs(60);
#[cfg(not(test))]
const WORKSPACE_FILE_WATCH_RECV_TIMEOUT_MS: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub(crate) struct WorkspaceFileWatchScope {
    pub(crate) root_path: PathBuf,
    pub(crate) session_id: Option<String>,
}

#[cfg(not(test))]
pub(crate) fn run_workspace_file_watcher(state: AppState) {
    let live_watch_roots = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        Arc::clone(&inner.workspace_watch_live_roots)
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.live_watch_roots = Some(Arc::clone(&live_watch_roots));
    let pending = Arc::new(Mutex::new(pending));
    let callback_pending = Arc::clone(&pending);
    // Only a wake is queued. The bounded trie owns all pending path state.
    let (event_tx, event_rx) = mpsc::sync_channel::<()>(1);
    live_watch_roots
        .lock()
        .expect("workspace live watch roots mutex poisoned")
        .bind_wake(event_tx.clone());
    let mut watcher = match RecommendedWatcher::new(
        move |result: notify::Result<NotifyEvent>| {
            let now = std::time::Instant::now();
            let (log_error, has_pending) =
                ingest_workspace_notify_event(&callback_pending, result, now);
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

    let mut snapshot = WorkspaceWatchSnapshot::default();
    #[cfg(not(windows))]
    let mut retry_registration = None;
    #[cfg(windows)]
    let mut split = registrations::SplitWatches::default();
    let mut next_report = std::time::Instant::now() + WATCH_BACKSTOP;
    let mut next_registration_log = None;

    loop {
        let now = std::time::Instant::now();
        if now >= next_report {
            let counts = std::mem::take(
                &mut pending
                    .lock()
                    .expect("workspace pending mutex poisoned")
                    .counts,
            );
            if counts.delivered != 0 {
                eprintln!(
                    "file watch> delivered={} dropped={} ignored_paths scratch={} git={} target={} other={}",
                    counts.delivered,
                    counts.dropped,
                    counts.scratch,
                    counts.git,
                    counts.target,
                    counts.other
                );
            }
            next_report = now + WATCH_BACKSTOP;
        }
        let batch = {
            let mut pending = pending.lock().expect("workspace pending mutex poisoned");
            if pending.due(now) {
                pending.take()
            } else {
                WorkspaceDirtyBatch::default()
            }
        };
        // Snapshot after take: an event accepted via a newly registered
        // live root must never drain against a cut older than its ingress.
        let refreshed = snapshot.refresh_for_batch(&state, &pending, now, &batch);
        let mut apply = |path: &FsPath, mode: Option<RecursiveMode>| {
            #[cfg(windows)]
            let backend_path = &windows_watch_path(path);
            #[cfg(not(windows))]
            let backend_path = path;
            let result = match mode {
                Some(mode) => watcher.watch(backend_path, mode),
                None => watcher.unwatch(backend_path),
            };
            if let Err(err) = result {
                if next_registration_log.is_none_or(|due| now >= due) {
                    next_registration_log = Some(now + Duration::from_secs(30));
                    eprintln!(
                        "file watch> registration {mode:?} failed for {}: {err} (rate limited to once per 30s)",
                        path.display()
                    );
                }
                return false;
            }
            true
        };
        #[cfg(windows)]
        split.sync(&mut snapshot, &pending, now, refreshed, &state, &mut apply);
        #[cfg(not(windows))]
        if refreshed || retry_registration.is_some_and(|due| now >= due) {
            let missing = snapshot.plan.reconcile(|path, action| {
                apply(
                    path,
                    (action == registrations::Registration::Install)
                        .then_some(RecursiveMode::Recursive),
                )
            });
            retry_registration = missing.then(|| std::time::Instant::now() + registrations::RETRY);
        }
        state.process_workspace_dirty_batch_with_roots(batch, &snapshot.roots);

        match event_rx.recv_timeout(WORKSPACE_FILE_WATCH_RECV_TIMEOUT_MS) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

// One consumer owns the last resolved cut. Registration wakes it immediately;
// the backstop also recovers paths that reappear without a backend event.
#[derive(Default)]
pub(crate) struct WorkspaceWatchSnapshot {
    pub(crate) roots: BTreeSet<PathBuf>,
    plan: registrations::WatchPlan,
    generation: u64,
    backstop: Option<std::time::Instant>,
}

impl WorkspaceWatchSnapshot {
    #[cfg(test)]
    pub(crate) fn refresh(
        &mut self,
        state: &AppState,
        pending: &Mutex<WorkspacePendingChanges>,
        now: std::time::Instant,
    ) -> bool {
        self.refresh_for_batch(state, pending, now, &[])
    }

    pub(crate) fn refresh_for_batch(
        &mut self,
        state: &AppState,
        pending: &Mutex<WorkspacePendingChanges>,
        now: std::time::Instant,
        batch: &[(PathBuf, WorkspaceDirtyFact)],
    ) -> bool {
        let changed = self.plan.changed(now, batch, &self.roots);
        let (refresh, hints, lost_roots) = {
            let mut pending = pending.lock().expect("workspace pending mutex poisoned");
            let refresh = std::mem::take(&mut pending.refresh_requested)
                || changed
                || self.backstop.is_none()
                || pending.live_watch_roots.as_ref().is_none_or(|live| {
                    live.lock()
                        .expect("workspace live watch roots mutex poisoned")
                        .current_generation()
                        != self.generation
                });
            (
                refresh,
                std::mem::take(&mut pending.resolution_hints),
                std::mem::take(&mut pending.lost_roots),
            )
        };
        if !refresh && !self.plan.resolution_changed(&hints, &self.roots) {
            if self.backstop.is_some_and(|deadline| now < deadline) {
                return false;
            }
            // A silent filesystem change need not invalidate the live
            // generation. Check the remaining paths in the existing plan
            // off locks before deciding to collect all session roots.
            if !self.plan.coverage_changed(&self.roots) {
                self.backstop = Some(now + WATCH_BACKSTOP);
                return false;
            }
        }
        // Neither collect under pending/live locks nor retire a root added
        // while the captured paths were canonicalized off the state lock.
        let (roots, generation, requests) = reconcile_workspace_pending_watch_roots(state, pending);
        self.plan.update(&roots, requests, lost_roots);
        self.roots = roots;
        self.generation = generation;
        self.backstop = Some(now + WATCH_BACKSTOP);
        true
    }
}

// Keep only requests whose physical destination cannot be inferred
// from the canonical root set. A folded hint may name several spellings.
#[derive(Default)]
pub(crate) struct WatchRequests {
    unresolved: BTreeSet<PathBuf>,
    redirects: Redirects,
}

type Redirects = BTreeMap<PathBuf, Vec<Arc<Redirect>>>;

struct Redirect {
    requested: String,
    target: PathBuf,
}

impl Redirect {
    fn changed(&self) -> bool {
        canonical_workspace_file_watch_root(&self.requested).as_ref() != Some(&self.target)
    }
}

pub(crate) fn reconcile_workspace_pending_watch_roots(
    state: &AppState,
    pending: &Mutex<WorkspacePendingChanges>,
) -> (BTreeSet<PathBuf>, u64, WatchRequests) {
    let (scopes, captured_generation, requests) =
        collect_workspace_file_watch_scopes_with_generation(state);
    let roots: BTreeSet<_> = scopes.into_iter().map(|scope| scope.root_path).collect();
    let ingress = roots.clone();
    let missing = requests
        .unresolved
        .iter()
        .map(|path| pending::resolution_key(path).into_owned())
        .collect();
    let redirected = requests.redirects.keys().cloned().collect();
    let mut pending = pending.lock().expect("workspace pending mutex poisoned");
    pending.watch_roots = ingress;
    pending.unresolved = missing;
    pending.redirected = redirected;
    if let Some(live) = &pending.live_watch_roots {
        live.lock()
            .expect("workspace live watch roots mutex poisoned")
            .prune_through(captured_generation);
    }
    (roots, captured_generation, requests)
}

#[cfg(test)]
pub(crate) fn collect_workspace_file_watch_scopes(
    state: &AppState,
) -> Vec<WorkspaceFileWatchScope> {
    collect_workspace_file_watch_scopes_with_generation(state).0
}

fn collect_workspace_file_watch_scopes_with_generation(
    state: &AppState,
) -> (Vec<WorkspaceFileWatchScope>, u64, WatchRequests) {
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
        #[cfg(test)]
        TEST_WATCH_SCOPE_VISITS.with(|n| n.set(n.get() + inner.sessions.len()));
        for record in &inner.sessions {
            if !record.is_local_session() {
                continue;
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
            }
        }
        (roots, captured_generation)
    };

    // Memoize canonicalization per trimmed raw root within this pass so
    // hundreds or thousands of sessions sharing a few workdirs only pay one
    // filesystem `canonicalize` per distinct path while keeping the exact same
    // per-session scope list and zero stale cross-call state.
    let mut canonical_cache = HashMap::<String, Option<PathBuf>>::new();
    let mut scopes = roots
        .into_iter()
        .filter_map(|(root, session_id)| {
            let trimmed = root.trim();
            if trimmed.is_empty() {
                return None;
            }
            let root_path = if let Some(cached) = canonical_cache.get(trimmed) {
                cached.clone()
            } else {
                let resolved = canonical_workspace_file_watch_root(trimmed);
                canonical_cache.insert(trimmed.to_owned(), resolved.clone());
                resolved
            }?;
            Some(WorkspaceFileWatchScope {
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
    let mut requests = WatchRequests::default();
    for (requested, resolved) in canonical_cache {
        if resolved.as_deref() == Some(FsPath::new(&requested)) {
            continue;
        }
        let path = normalize_user_facing_path(FsPath::new(&requested));
        match resolved {
            None => {
                requests.unresolved.insert(path);
            }
            Some(target) if target != path => requests
                .redirects
                .entry(pending::resolution_key(&path).into_owned())
                .or_default()
                .push(Arc::new(Redirect { requested, target })),
            Some(_) => {}
        }
    }
    (scopes, captured_generation, requests)
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_WATCH_SCOPE_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static TEST_WATCH_IGNORE_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static TEST_WATCH_ATTRIBUTION_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

pub(crate) fn canonical_workspace_file_watch_root(root: &str) -> Option<PathBuf> {
    let trimmed = root.trim();
    if trimmed.is_empty() {
        return None;
    }

    #[cfg(test)]
    TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.with(|count| count.set(count.get() + 1));

    let canonical = fs::canonicalize(trimmed).ok()?;
    canonical
        .is_dir()
        .then(|| normalize_user_facing_path(&canonical))
}

#[cfg(any(not(windows), test))]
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

/// Strictly per-drain-batch metadata lookup memo. Never retained across drain
/// batches; any path with a namespace event in the same batch bypasses the memo.
#[derive(Default)]
pub(super) struct WorkspaceBatchMetadataCache {
    namespace_touched: HashSet<PathBuf>,
    plain_dir_cache: HashMap<PathBuf, bool>,
}

impl WorkspaceBatchMetadataCache {
    pub(super) fn from_batch(batch: &[(PathBuf, WorkspaceDirtyFact)]) -> Self {
        let mut namespace_touched = HashSet::new();
        for (path, fact) in batch {
            if fact.kind == WorkspaceFileChangeKind::Subtree
                || fact.namespace_event
                || is_workspace_namespace_event_kind(fact.raw_kind)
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
        let plain = fs::symlink_metadata(entry).is_ok_and(|metadata| {
            metadata.is_dir() && !workspace_path_is_link_or_reparse(entry, &metadata)
        });
        if !skip_cache {
            self.plain_dir_cache.insert(cache_key, plain);
        }
        plain
    }
}

/// Windows reports attribute/security changes as Modify(Any), including for
/// directories. A directory's metadata hint is not a write to its children:
/// those have their own paths. Keep namespace events even when a replacement
/// directory already exists.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IgnoreRule {
    Scratch,
    Git,
    Target,
    Other,
}

fn workspace_scratch_name(name: &std::ffi::OsStr) -> bool {
    name == ".tmp" || (cfg!(windows) && name == ".evidence")
}

fn workspace_ignore_rule(path: &FsPath, root: &FsPath) -> Option<IgnoreRule> {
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
    for (depth, part) in relative.components().enumerate() {
        let name = part.as_os_str();
        if depth == 0 && workspace_scratch_name(name) {
            return Some(IgnoreRule::Scratch);
        }
        let value = name.to_string_lossy();
        if let Some(ignored) = IGNORED_COMPONENTS
            .iter()
            .find(|v| value.eq_ignore_ascii_case(v))
        {
            return Some(match *ignored {
                ".git" => IgnoreRule::Git,
                "target" => IgnoreRule::Target,
                _ => IgnoreRule::Other,
            });
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn is_ignored_workspace_file_event_path(path: &FsPath, root: &FsPath) -> bool {
    workspace_ignore_rule(path, root).is_some()
}

#[cfg(test)]
pub(crate) fn workspace_file_event_is_ignored(path: &FsPath, roots: &[PathBuf]) -> bool {
    let roots = roots.iter().cloned().collect();
    classify_workspace_path(&normalize_user_facing_path(path), &roots, None).is_err()
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_ROOT_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn contains_root(roots: &BTreeSet<PathBuf>, path: &FsPath) -> bool {
    #[cfg(test)]
    TEST_ROOT_LOOKUPS.with(|n| n.set(n.get() + 1));
    roots.contains(path)
}

// Path ordering compares components, so the first root at or above this
// lower bound is the only candidate we need to check for subtree coverage.
fn covers_root(path: &FsPath, roots: &BTreeSet<PathBuf>) -> bool {
    #[cfg(test)]
    TEST_ROOT_LOOKUPS.with(|n| n.set(n.get() + 1));
    roots
        .range::<FsPath, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
        .next()
        .is_some_and(|root| root.starts_with(path))
}

// A kept path may also cover a selected root. Compute this once at ingress,
// before removal or rename can make that root disappear from the next cut.
fn classify_workspace_path(
    path: &FsPath,
    roots: &BTreeSet<PathBuf>,
    live: Option<&WorkspaceWatchLiveRoots>,
) -> Result<bool, IgnoreRule> {
    if covers_root(path, roots) || live.is_some_and(|live| live.covered_by(path)) {
        return Ok(true);
    }
    if path
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Ok(false);
    }
    // Walk deepest first across both indexes. Unowned paths stay observable.
    for ancestor in path.ancestors() {
        if contains_root(roots, ancestor) || live.is_some_and(|live| live.contains(ancestor)) {
            if let Some(reason) = workspace_ignore_rule(path, ancestor) {
                return Err(reason);
            }
            break;
        }
    }
    Ok(false)
}

// notify passes its key directly to CreateFileW. A child can exceed MAX_PATH
// even if its root fits. Derive the same key after removal without any I/O.
#[cfg(windows)]
fn windows_watch_path(path: &FsPath) -> PathBuf {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};

    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return path.to_owned();
    };
    let mut name = OsString::from(r"\\?\");
    match prefix.kind() {
        Prefix::Disk(_) if path.has_root() => name.push(prefix.as_os_str()),
        Prefix::UNC(server, share) => {
            name.push(r"UNC\");
            name.push(server);
            name.push(r"\");
            name.push(share);
        }
        _ => return path.to_owned(),
    }
    // Verbatim paths require backslashes. Preserve the original UTF-16 names.
    name.push(r"\");
    for (index, part) in parts.skip(1).enumerate() {
        if index != 0 {
            name.push(r"\");
        }
        name.push(part);
    }
    name.into()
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

pub(crate) fn workspace_path_is_link_or_reparse(path: &FsPath, metadata: &fs::Metadata) -> bool {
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

/// Ingests one `notify` event into `pending` without performing filesystem I/O
/// while the pending mutex is locked.
pub(crate) fn ingest_workspace_notify_event(
    pending: &Mutex<WorkspacePendingChanges>,
    result: notify::Result<NotifyEvent>,
    now: std::time::Instant,
) -> (bool, bool) {
    let mut pending = pending.lock().expect("workspace pending mutex poisoned");
    let log_error = result.is_err() && pending.error_log_due(now);
    pending.ingest(result, now);
    let wake = pending.oldest.is_some()
        || pending.refresh_requested
        || !pending.resolution_hints.is_empty();
    #[cfg(windows)]
    let wake = wake || pending.namespace.reset || !pending.namespace.children.is_empty();
    (log_error, wake)
}
