// Callback-owned dirty paths. One component trie is shared by every scope;
// overflow widens a notification instead of discarding it. No filesystem I/O
// or session lookup runs while this structure is locked.

use super::{
    WorkspaceEventClass, merge_workspace_file_change_kind, workspace_file_change_kind,
    workspace_file_event_classification,
};
use crate::api_sse::WorkspaceFileChangeKind;
use crate::paths::normalize_user_facing_path;
use notify::{Event as NotifyEvent, EventKind as NotifyEventKind};
use std::collections::BTreeMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
pub(crate) const WORKSPACE_PENDING_NODES: usize = 4096;
pub(crate) const WORKSPACE_PENDING_BYTES: usize = 256 * 1024;
const WORKSPACE_PENDING_CHILDREN: usize = 64;
const WORKSPACE_PENDING_DEPTH: usize = 64;
pub(crate) const WORKSPACE_PENDING_PATH_BYTES: usize = 16 * 1024;

pub(super) fn is_workspace_namespace_event_kind(raw_kind: Option<NotifyEventKind>) -> bool {
    matches!(
        raw_kind,
        Some(
            NotifyEventKind::Create(_)
                | NotifyEventKind::Remove(_)
                | NotifyEventKind::Modify(notify::event::ModifyKind::Name(_))
                | NotifyEventKind::Any
                | NotifyEventKind::Other
        )
    )
}

#[derive(Clone, Copy)]
pub(crate) struct WorkspaceDirtyFact {
    pub(crate) kind: WorkspaceFileChangeKind,
    // Preserve coverage selected at ingress even if deletion or rename makes
    // the root impossible to canonicalize before this fact is drained.
    pub(crate) covers_watched_root: bool,
    // Set when a direct namespace event (create, remove, rename, or ambiguous
    // Any/Other) landed on this node itself. Preserved across `merge()` even
    // when `raw_kind` clears, so per-batch metadata caching never trusts a
    // cached plain-dir answer for a replaced ancestor.
    pub(crate) namespace_event: bool,
    pub(crate) raw_kind: Option<NotifyEventKind>,
}

impl WorkspaceDirtyFact {
    pub(crate) fn merge(&mut self, other: Self) {
        self.kind = merge_workspace_file_change_kind(self.kind, other.kind);
        self.covers_watched_root |= other.covers_watched_root;
        self.namespace_event |= other.namespace_event;
        if self.raw_kind != other.raw_kind {
            self.raw_kind = None;
        }
    }
}

pub(crate) struct WorkspaceDirtyNode {
    pub(crate) children: BTreeMap<std::ffi::OsString, WorkspaceDirtyNode>,
    // Summary includes descendants, even after they have been collapsed.
    pub(crate) summary: Option<WorkspaceDirtyFact>,
    // A path's own fact never includes its children's facts. Only an actual
    // collapse emits the aggregate, otherwise metadata filtering needs this.
    pub(crate) terminal: Option<WorkspaceDirtyFact>,
    pub(crate) subtree: bool,
    pub(crate) nodes: usize,
    pub(crate) bytes: usize,
    pub(crate) delivery: usize,
}

impl Default for WorkspaceDirtyNode {
    fn default() -> Self {
        Self {
            children: BTreeMap::new(),
            summary: None,
            terminal: None,
            subtree: false,
            nodes: 1,
            bytes: std::mem::size_of::<Self>(),
            delivery: 0,
        }
    }
}

impl WorkspaceDirtyNode {
    // Child totals are cached: insertion only revisits the path and at most
    // CHILDREN siblings per level, never recursively scans the whole trie.
    pub(crate) fn refresh(&mut self, prefix: usize) {
        self.nodes = 1;
        self.bytes = std::mem::size_of::<Self>();
        self.delivery = if self.terminal.is_some() {
            prefix + std::mem::size_of::<WorkspaceDirtyFact>()
        } else {
            0
        };
        for (key, child) in &self.children {
            self.nodes += child.nodes;
            self.bytes += child.bytes + key.capacity() * std::mem::size_of::<u16>() + 128;
            self.delivery += child.delivery;
        }
    }

    pub(crate) fn collapse(&mut self, prefix: usize) {
        self.children.clear();
        self.subtree = true;
        if let Some(fact) = &mut self.summary {
            fact.kind = WorkspaceFileChangeKind::Subtree;
        }
        self.terminal = self.summary;
        self.refresh(prefix);
    }

    pub(crate) fn insert(
        &mut self,
        parts: &[std::ffi::OsString],
        mut fact: WorkspaceDirtyFact,
        prefix: usize,
    ) {
        // A direct namespace event landing on a node itself marks
        // `namespace_event` before merging or returning on an already-collapsed
        // node, so ancestor metadata caching never reuses a plain-dir answer
        // across a possible replacement. Ancestor nodes see non-empty `parts`
        // and remain unmarked.
        if parts.is_empty() && is_workspace_namespace_event_kind(fact.raw_kind) {
            fact.namespace_event = true;
        }
        match &mut self.summary {
            Some(summary) => summary.merge(fact),
            None => self.summary = Some(fact),
        }
        if self.subtree {
            self.terminal = self.summary.map(|mut fact| {
                fact.kind = WorkspaceFileChangeKind::Subtree;
                fact
            });
            return;
        }
        let Some((head, tail)) = parts.split_first() else {
            match &mut self.terminal {
                Some(own) => own.merge(fact),
                None => self.terminal = Some(fact),
            }
            if fact.kind == WorkspaceFileChangeKind::Subtree {
                self.collapse(prefix);
            }
            self.refresh(prefix);
            return;
        };
        if !self.children.contains_key(head) && self.children.len() >= WORKSPACE_PENDING_CHILDREN {
            self.collapse(prefix);
            return;
        }
        self.children.entry(head.clone()).or_default().insert(
            tail,
            fact,
            prefix + head.len() * 2 + 1,
        );
        self.refresh(prefix);
    }

    pub(crate) fn usage(&self) -> (usize, usize) {
        (self.nodes, self.bytes)
    }

    pub(crate) fn delivery_bytes(&self, _prefix: usize) -> usize {
        self.delivery
    }

    // Overflow follows only the inserted path. Prefer its deepest ancestor
    // that pays the deficit, rather than widening an unrelated deeper path.
    fn collapse_candidate(
        &self,
        parts: &[std::ffi::OsString],
        need_nodes: usize,
        need_bytes: usize,
        prefix: usize,
    ) -> Option<usize> {
        if let Some((head, tail)) = parts.split_first() {
            if let Some(depth) = self.children.get(head).and_then(|child| {
                child.collapse_candidate(tail, need_nodes, need_bytes, prefix + head.len() * 2 + 1)
            }) {
                return Some(depth + 1);
            }
        }
        let saved_bytes = (self.bytes + self.delivery).saturating_sub(
            std::mem::size_of::<Self>() + prefix + std::mem::size_of::<WorkspaceDirtyFact>(),
        );
        (!self.children.is_empty() && self.nodes - 1 >= need_nodes && saved_bytes >= need_bytes)
            .then_some(0)
    }

    fn collapse_at(&mut self, parts: &[std::ffi::OsString], prefix: usize) {
        if let Some((head, tail)) = parts.split_first() {
            self.children
                .get_mut(head)
                .expect("selected collapse node")
                .collapse_at(tail, prefix + head.len() * 2 + 1);
            self.refresh(prefix);
        } else {
            self.collapse(prefix);
        }
    }

    pub(crate) fn drain(self, path: &mut PathBuf, out: &mut Vec<(PathBuf, WorkspaceDirtyFact)>) {
        if let Some(fact) = self.terminal {
            out.push((path.clone(), fact));
        }
        for (part, child) in self.children {
            let previous = path.clone();
            path.push(part);
            child.drain(path, out);
            *path = previous;
        }
    }
}

#[derive(Default)]
pub(crate) struct WorkspaceWatchLiveRoots {
    generation: u64,
    roots: BTreeMap<PathBuf, u64>,
}

impl WorkspaceWatchLiveRoots {
    pub(crate) fn insert(&mut self, root: PathBuf) {
        self.generation = self.generation.saturating_add(1);
        self.roots.insert(root, self.generation);
    }

    pub(crate) fn current_generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn prune_through(&mut self, captured_generation: u64) {
        self.roots
            .retain(|_, registered_at| *registered_at > captured_generation);
    }

    pub(crate) fn roots_vec(&self) -> Vec<PathBuf> {
        self.roots.keys().cloned().collect()
    }
}

#[derive(Default)]
pub(crate) struct WorkspacePendingChanges {
    pub(crate) root: WorkspaceDirtyNode,
    pub(crate) watch_roots: Vec<PathBuf>,
    pub(crate) live_watch_roots: Option<Arc<Mutex<WorkspaceWatchLiveRoots>>>,
    pub(crate) oldest: Option<std::time::Instant>,
    pub(crate) newest: Option<std::time::Instant>,
    last_error_log: Option<std::time::Instant>,
}

impl WorkspacePendingChanges {
    pub(crate) fn ingest(&mut self, result: notify::Result<NotifyEvent>, now: std::time::Instant) {
        match result {
            Ok(event) if !event.need_rescan() => {
                if let Some(mut kind) = workspace_file_change_kind(&event.kind) {
                    if matches!(
                        event.kind,
                        NotifyEventKind::Create(notify::event::CreateKind::Folder)
                            | NotifyEventKind::Remove(
                                notify::event::RemoveKind::Folder | notify::event::RemoveKind::Any
                            )
                            | NotifyEventKind::Modify(notify::event::ModifyKind::Name(_))
                    ) {
                        kind = WorkspaceFileChangeKind::Subtree;
                    }
                    let live_roots: Vec<PathBuf> = self
                        .live_watch_roots
                        .as_ref()
                        .map(|live| {
                            live.lock()
                                .expect("workspace live watch roots mutex poisoned")
                                .roots_vec()
                        })
                        .unwrap_or_default();
                    for path in &event.paths {
                        let class = workspace_file_event_classification(
                            path,
                            &self.watch_roots,
                            &live_roots,
                        );
                        if class != WorkspaceEventClass::Observe {
                            continue;
                        }
                        let normalized = normalize_user_facing_path(path);
                        let covers_root = self
                            .watch_roots
                            .iter()
                            .chain(live_roots.iter())
                            .any(|root| root.starts_with(&normalized));
                        self.insert(
                            path,
                            WorkspaceDirtyFact {
                                kind,
                                covers_watched_root: kind == WorkspaceFileChangeKind::Subtree
                                    && covers_root,
                                namespace_event: false,
                                raw_kind: Some(event.kind),
                            },
                            now,
                        );
                    }
                }
            }
            _ => {
                self.insert(
                    FsPath::new(""),
                    WorkspaceDirtyFact {
                        kind: WorkspaceFileChangeKind::Subtree,
                        covers_watched_root: false,
                        namespace_event: false,
                        raw_kind: None,
                    },
                    now,
                );
            }
        }
    }

    pub(crate) fn insert(
        &mut self,
        path: &FsPath,
        fact: WorkspaceDirtyFact,
        now: std::time::Instant,
    ) {
        self.oldest.get_or_insert(now);
        self.newest = Some(now);
        // Only an unplaceable path or backend loss needs a global marker.
        // Long paths retain the deepest bounded ancestor instead.
        if !path.is_absolute()
            || path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            self.root.insert(&[], fact, 0);
            self.root.collapse(0);
            return;
        }
        let mut parts = Vec::new();
        let mut retained_bytes = 0;
        let mut fact = fact;
        for part in path.components() {
            retained_bytes += part.as_os_str().len() * 2 + 1;
            if parts.len() >= WORKSPACE_PENDING_DEPTH
                || retained_bytes > WORKSPACE_PENDING_PATH_BYTES
            {
                fact.kind = WorkspaceFileChangeKind::Subtree;
                break;
            }
            parts.push(part.as_os_str().to_owned());
        }
        self.root.insert(&parts, fact, 0);
        let (nodes, bytes) = self.root.usage();
        if nodes > WORKSPACE_PENDING_NODES
            || bytes + self.root.delivery_bytes(0) > WORKSPACE_PENDING_BYTES
        {
            let depth = self
                .root
                .collapse_candidate(
                    &parts,
                    nodes.saturating_sub(WORKSPACE_PENDING_NODES),
                    (bytes + self.root.delivery).saturating_sub(WORKSPACE_PENDING_BYTES),
                    0,
                )
                .expect("root collapse always fits the budget");
            self.root.collapse_at(&parts[..depth], 0);
        }
    }

    // The callback logs outside this mutex, with no backend-controlled text.
    pub(super) fn error_log_due(&mut self, now: std::time::Instant) -> bool {
        if self
            .last_error_log
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(30))
        {
            return false;
        }
        self.last_error_log = Some(now);
        true
    }

    pub(crate) fn due(&self, now: std::time::Instant) -> bool {
        self.oldest
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
            || self
                .newest
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(250))
    }

    pub(crate) fn take(&mut self) -> Vec<(PathBuf, WorkspaceDirtyFact)> {
        self.oldest = None;
        self.newest = None;
        let mut out = Vec::new();
        std::mem::take(&mut self.root).drain(&mut PathBuf::new(), &mut out);
        out
    }
}

#[cfg(test)]
mod workspace_pending_tests {
    use super::*;

    fn fact() -> WorkspaceDirtyFact {
        WorkspaceDirtyFact {
            kind: WorkspaceFileChangeKind::Modified,
            covers_watched_root: false,
            namespace_event: false,
            raw_kind: None,
        }
    }

    #[test]
    fn ingress_ignores_only_descendants_of_the_deepest_known_root() {
        let base = PathBuf::from(if cfg!(windows) {
            "C:/watch-fixture"
        } else {
            "/watch-fixture"
        });
        let now = std::time::Instant::now();
        for ancestor in ["target", "dist", "node_modules"] {
            let root = base.join(ancestor).join("project");
            let mut pending = WorkspacePendingChanges {
                watch_roots: vec![root.clone()],
                ..WorkspacePendingChanges::default()
            };
            let source = root.join("src/main.rs");
            pending.ingest(
                Ok(
                    NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                        .add_path(source.clone()),
                ),
                now,
            );
            let batch = pending.take();
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].0, source);
            for child in ["target", "dist", "node_modules", ".git", ".tmp"] {
                pending.ingest(
                    Ok(
                        NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                            .add_path(root.join(child).join("generated")),
                    ),
                    now,
                );
            }
            assert!(pending.take().is_empty());

            let nested = root.join("target/nested-project");
            pending.watch_roots.push(nested.clone());
            let nested_source = nested.join("src/main.rs");
            pending.ingest(
                Ok(
                    NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                        .add_path(nested_source.clone()),
                ),
                now,
            );
            let batch = pending.take();
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].0, nested_source);
            pending.ingest(
                Ok(
                    NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                        .add_path(root.join("target")),
                ),
                now,
            );
            let batch = pending.take();
            assert_eq!(
                batch.len(),
                1,
                "retain coverage of the separately watched repository"
            );
            assert_eq!(batch[0].0, root.join("target"));
            assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Subtree);
        }
    }

    #[test]
    fn ingress_keeps_unknown_roots_until_scope_refresh() {
        let root = PathBuf::from(if cfg!(windows) {
            "C:/watch-fixture"
        } else {
            "/watch-fixture"
        });
        let path = root.join("target/new-project/source.rs");
        let mut pending = WorkspacePendingChanges::default();
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(path.clone()),
            ),
            std::time::Instant::now(),
        );
        let batch = pending.take();
        assert_eq!(
            batch.len(),
            1,
            "unknown scope is not evidence to drop a source event"
        );
        assert_eq!(batch[0].0, path);
    }

    #[test]
    fn burst_is_bounded_and_every_path_is_covered() {
        let mut pending = WorkspacePendingChanges::default();
        let root = std::env::current_dir().unwrap();
        let paths: Vec<_> = (0..20000)
            .map(|i| root.join(format!("fixture/d{}/f{i}", i / 100)))
            .collect();
        let now = std::time::Instant::now();
        for path in &paths {
            pending.insert(path, fact(), now);
            let (nodes, bytes) = pending.root.usage();
            assert!(nodes <= WORKSPACE_PENDING_NODES);
            assert!(bytes <= WORKSPACE_PENDING_BYTES);
        }
        let batch = pending.take();
        for path in paths {
            assert!(batch.iter().any(|(covered, f)| covered == &path
                || f.kind == WorkspaceFileChangeKind::Subtree && path.starts_with(covered)));
        }
    }

    #[test]
    fn repeats_never_postpone_oldest_deadline() {
        let mut pending = WorkspacePendingChanges::default();
        let path = std::env::current_dir().unwrap().join("src/file.rs");
        let now = std::time::Instant::now();
        for i in 0..11 {
            pending.insert(&path, fact(), now + Duration::from_millis(i * 100));
        }
        assert!(pending.due(now + Duration::from_secs(1)));
        let batch = pending.take();
        assert_eq!(batch.len(), 1);
        assert!(!pending.due(now + Duration::from_secs(3)));
    }

    #[test]
    fn ingest_create_then_delete_keeps_one_modified_fact() {
        let path = PathBuf::from(if cfg!(windows) {
            "C:/transient-fixture/file.rs"
        } else {
            "/transient-fixture/file.rs"
        });
        let now = std::time::Instant::now();
        let mut pending = WorkspacePendingChanges::default();
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(path.clone()),
            ),
            now,
        );
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::File))
                    .add_path(path.clone()),
            ),
            now + Duration::from_millis(1),
        );
        let batch = pending.take();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, path);
        assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Modified);
    }

    #[test]
    fn ingest_separate_windows_rename_from_and_to_keeps_both_subtrees() {
        let root = PathBuf::from(if cfg!(windows) {
            "C:/rename-fixture"
        } else {
            "/rename-fixture"
        });
        let old = root.join("old");
        let new = root.join("new");
        let mut pending = WorkspacePendingChanges::default();
        let now = std::time::Instant::now();
        for (mode, path) in [
            (notify::event::RenameMode::From, &old),
            (notify::event::RenameMode::To, &new),
        ] {
            pending.ingest(
                Ok(
                    NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Name(
                        mode,
                    )))
                    .add_path(path.clone()),
                ),
                now,
            );
        }
        let batch = pending.take();
        assert_eq!(batch.len(), 2);
        for path in [&old, &new] {
            let (_, fact) = batch
                .iter()
                .find(|(covered, _)| covered == path)
                .expect("both rename endpoints retained");
            assert_eq!(fact.kind, WorkspaceFileChangeKind::Subtree);
        }
    }

    #[test]
    fn long_paths_keep_the_deepest_bounded_ancestor() {
        let mut pending = WorkspacePendingChanges::default();
        let root = std::env::current_dir().unwrap();
        let now = std::time::Instant::now();
        pending.insert(&root.join("src/a"), fact(), now);
        pending.insert(&root.join("src2/a"), fact(), now);
        assert_eq!(pending.take().len(), 2);
        pending.insert(
            &root.join("a".repeat(WORKSPACE_PENDING_PATH_BYTES + 1)),
            fact(),
            now,
        );
        let batch = pending.take();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, root);
        assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Subtree);
        let deep = (0..WORKSPACE_PENDING_DEPTH + 20)
            .fold(root.clone(), |path, n| path.join(format!("d{n}")));
        pending.insert(&deep, fact(), now);
        let batch = pending.take();
        assert!(!batch[0].0.as_os_str().is_empty());
        assert!(deep.starts_with(&batch[0].0));
        assert_ne!(deep, batch[0].0);
    }

    #[test]
    fn own_metadata_fact_is_not_replaced_by_descendant_summary() {
        let root = std::env::current_dir().unwrap().join("directory");
        let mut pending = WorkspacePendingChanges::default();
        let mut own = fact();
        own.raw_kind = Some(NotifyEventKind::Modify(notify::event::ModifyKind::Any));
        pending.insert(&root, own, std::time::Instant::now());
        let mut child = fact();
        child.kind = WorkspaceFileChangeKind::Deleted;
        pending.insert(&root.join("child"), child, std::time::Instant::now());
        let batch = pending.take();
        assert_eq!(batch.len(), 2);
        let own = batch.iter().find(|(path, _)| path == &root).unwrap().1;
        assert_eq!(own.kind, WorkspaceFileChangeKind::Modified);
        assert_eq!(
            own.raw_kind,
            Some(NotifyEventKind::Modify(notify::event::ModifyKind::Any))
        );
    }

    #[test]
    fn byte_budget_does_not_widen_a_deeper_path_in_another_root() {
        let root = std::env::current_dir().unwrap();
        let isolated =
            root.join("isolated-root/one/two/three/four/five/six/seven/eight/nine/source.rs");
        let burst = root.join("burst-root/src");
        let mut pending = WorkspacePendingChanges::default();
        let now = std::time::Instant::now();
        pending.insert(&isolated, fact(), now);
        // Fewer than CHILDREN siblings at every level: widening here must
        // come from the total byte budget, not the per-node child limit.
        let paths: Vec<_> = (0..3000)
            .map(|n| burst.join(format!("d{}/f{}.rs", n / 48, n % 48)))
            .collect();
        for path in &paths {
            pending.insert(path, fact(), now);
            assert!(pending.root.nodes <= WORKSPACE_PENDING_NODES);
            assert!(pending.root.bytes + pending.root.delivery <= WORKSPACE_PENDING_BYTES);
        }
        let batch = pending.take();
        let isolated_fact = batch
            .iter()
            .find(|(path, _)| path == &isolated)
            .expect("the unrelated deeper path stays exact")
            .1;
        assert_eq!(isolated_fact.kind, WorkspaceFileChangeKind::Modified);
        assert!(batch.iter().any(|(path, fact)| path.starts_with(&burst)
            && fact.kind == WorkspaceFileChangeKind::Subtree));
        assert!(
            batch
                .iter()
                .all(|(path, _)| path == &isolated || path.starts_with(&burst))
        );
        for path in paths {
            assert!(batch.iter().any(|(cover, fact)| cover == &path
                || fact.kind == WorkspaceFileChangeKind::Subtree && path.starts_with(cover)));
        }
    }

    #[test]
    fn byte_budget_collapse_stays_local_and_cached_accounting_is_exact() {
        fn audit(node: &WorkspaceDirtyNode, prefix: usize) -> (usize, usize, usize) {
            let mut total = (
                1,
                std::mem::size_of::<WorkspaceDirtyNode>(),
                if node.terminal.is_some() {
                    prefix + std::mem::size_of::<WorkspaceDirtyFact>()
                } else {
                    0
                },
            );
            for (key, child) in &node.children {
                let stats = audit(child, prefix + key.len() * 2 + 1);
                total.0 += stats.0;
                total.1 += stats.1 + key.capacity() * std::mem::size_of::<u16>() + 128;
                total.2 += stats.2;
            }
            assert_eq!((node.nodes, node.bytes, node.delivery), total);
            total
        }
        let root = std::env::current_dir().unwrap();
        let a = root.join("alpha");
        let b = root.join("beta/unchanged.rs");
        let mut pending = WorkspacePendingChanges::default();
        let now = std::time::Instant::now();
        pending.insert(&b, fact(), now);
        let paths: Vec<_> = (0..3000)
            .map(|n| a.join(format!("d{}/f{}", n / 50, n % 50)))
            .collect();
        for path in &paths {
            pending.insert(path, fact(), now);
            let (nodes, bytes, delivery) = audit(&pending.root, 0);
            assert!(
                nodes <= WORKSPACE_PENDING_NODES && bytes + delivery <= WORKSPACE_PENDING_BYTES
            );
        }
        let batch = pending.take();
        assert!(
            batch
                .iter()
                .any(|(path, fact)| path == &b && fact.kind != WorkspaceFileChangeKind::Subtree)
        );
        assert!(
            batch.iter().any(|(path, fact)| path.starts_with(&a)
                && fact.kind == WorkspaceFileChangeKind::Subtree)
        );
        assert!(
            batch
                .iter()
                .all(|(path, _)| path == &b || path.starts_with(&a))
        );
        assert!(
            paths
                .iter()
                .all(|path| batch.iter().any(|(cover, fact)| cover == path
                    || fact.kind == WorkspaceFileChangeKind::Subtree && path.starts_with(cover)))
        );
    }

    #[test]
    fn empty_non_rescan_events_do_not_invalidate_and_errors_are_rate_limited() {
        let mut pending = WorkspacePendingChanges::default();
        let now = std::time::Instant::now();
        for kind in [
            NotifyEventKind::Other,
            NotifyEventKind::Access(notify::event::AccessKind::Any),
        ] {
            pending.ingest(Ok(NotifyEvent::new(kind)), now);
        }
        assert!(pending.take().is_empty());
        assert!(pending.error_log_due(now));
        assert!(!pending.error_log_due(now + Duration::from_secs(29)));
        assert!(pending.error_log_due(now + Duration::from_secs(30)));
    }

    #[test]
    fn rename_delete_and_backend_loss_keep_covering_notifications() {
        // Virtual paths avoid coupling ingress filtering to the checkout's
        // ignored build-directory ancestors. This test touches no filesystem.
        let root = PathBuf::from(if cfg!(windows) {
            "C:/workspace-trie-fixture"
        } else {
            "/workspace-trie-fixture"
        });
        let old = root.join("old/subdir");
        let new = root.join("new/subdir");
        let now = std::time::Instant::now();
        let mut pending = WorkspacePendingChanges::default();
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Both,
                )))
                .add_path(old.clone())
                .add_path(new.clone()),
            ),
            now,
        );
        let batch = pending.take();
        assert_eq!(batch.len(), 2);
        for path in [&old, &new] {
            assert!(
                batch
                    .iter()
                    .any(|(p, f)| p == path && f.kind == WorkspaceFileChangeKind::Subtree)
            );
        }
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::Folder))
                    .add_path(new),
            ),
            now,
        );
        assert_eq!(pending.take()[0].1.kind, WorkspaceFileChangeKind::Subtree);
        pending.ingest(Err(notify::Error::generic("overflow")), now);
        let batch = pending.take();
        assert!(batch[0].0.as_os_str().is_empty());
        assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Subtree);
    }
}
