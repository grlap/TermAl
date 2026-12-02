// Callback-owned dirty paths. One component trie is shared by every scope;
// overflow widens a notification instead of discarding it. No filesystem I/O
// or session lookup runs while this structure is locked.

use super::*;
pub(crate) const WORKSPACE_PENDING_NODES: usize = 4096;
pub(crate) const WORKSPACE_PENDING_BYTES: usize = 256 * 1024;
const WORKSPACE_PENDING_SCRATCH_ROOTS_EARLY_DRAIN: usize = 32;
const WORKSPACE_PENDING_SCRATCH_MAX_ROOTS: usize = 128;
const WORKSPACE_PENDING_SCRATCH_CHILDREN: usize = 512;
const WORKSPACE_PENDING_SCRATCH_NODES_PER_ROOT: usize = 1536;
const WORKSPACE_PENDING_SCRATCH_BYTES_PER_ROOT: usize = 256 * 1024;
const WORKSPACE_PENDING_SCRATCH_TOTAL_NODES: usize = 4096;
const WORKSPACE_PENDING_SCRATCH_TOTAL_BYTES: usize = 512 * 1024;
const WORKSPACE_PENDING_SCRATCH_EARLY_DRAIN_NODES: usize = 256;
const WORKSPACE_PENDING_CHILDREN: usize = 64;
const WORKSPACE_PENDING_DEPTH: usize = 64;
const WORKSPACE_PENDING_PATH_BYTES: usize = 16 * 1024;

// Lexical overlap only; never resolves filesystem paths under StateInner.
pub(crate) fn workspace_subtree_contains(path: &str, root: &FsPath) -> bool {
    if path.is_empty() {
        return true;
    }
    let key = |path: &FsPath| {
        let text = normalize_user_facing_path(path)
            .to_string_lossy()
            .replace('\\', "/");
        #[cfg(any(windows, target_os = "macos"))]
        let text = text.to_lowercase();
        text.trim_end_matches('/').to_owned()
    };
    let path = key(FsPath::new(path));
    let root = key(root);
    path == root || root.starts_with(&(path + "/"))
}

fn is_scratch_namespace_event_kind(raw_kind: Option<NotifyEventKind>) -> bool {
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
    // Set when this fact was captured only to inspect a root-level `.tmp/`
    // path for symlink/junction aliases into source while an Engram check is
    // open. Never published to UI SSE or `git check-ignore`.
    pub(crate) scratch_alias_only: bool,
    // Set when bounded scratch coalescing dropped descendant path detail
    // (at `<root>/.tmp` or any scratch descendant) so drain can emit an
    // explicit scoped observation-loss diagnostic without fabricating writes.
    pub(crate) scratch_collapsed: bool,
    // Set when a direct Subtree namespace event (rename/folder create/remove)
    // landed on this scratch node itself, so drain does not attribute collapsed
    // descendant writes through a potentially retargeted symlink/junction.
    pub(crate) scratch_namespace_event: bool,
    pub(crate) first: EngramWatcherArrival,
    pub(crate) last: EngramWatcherArrival,
    pub(crate) raw_kind: Option<NotifyEventKind>,
    pub(crate) observation: Option<WorkspaceWatchObservation>,
}

impl WorkspaceDirtyFact {
    pub(crate) fn merge(&mut self, other: Self) {
        self.kind = merge_workspace_file_change_kind(self.kind, other.kind);
        self.covers_watched_root |= other.covers_watched_root;
        self.scratch_alias_only &= other.scratch_alias_only;
        self.scratch_collapsed |= other.scratch_collapsed;
        self.scratch_namespace_event |= other.scratch_namespace_event;
        if self.raw_kind != other.raw_kind {
            self.raw_kind = None;
        }
        if other.first.order < self.first.order {
            self.first = other.first;
            self.observation = other.observation;
        }
        if other.last.order > self.last.order {
            self.last = other.last;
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
    pub(crate) has_scratch_collapse: bool,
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
            has_scratch_collapse: false,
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
        self.has_scratch_collapse = self.terminal.is_some_and(|fact| fact.scratch_collapsed);
        for (key, child) in &self.children {
            self.nodes += child.nodes;
            self.bytes += child.bytes + key.capacity() * std::mem::size_of::<u16>() + 128;
            self.delivery += child.delivery;
            self.has_scratch_collapse |= child.has_scratch_collapse;
        }
    }

    pub(crate) fn collapse(&mut self, prefix: usize) {
        let dropped_children = !self.children.is_empty();
        self.children.clear();
        self.subtree = true;
        if let Some(fact) = &mut self.summary {
            fact.kind = WorkspaceFileChangeKind::Subtree;
            if dropped_children && fact.scratch_alias_only {
                fact.scratch_collapsed = true;
            }
        }
        self.terminal = self.summary;
        self.refresh(prefix);
    }

    pub(crate) fn insert(
        &mut self,
        parts: &[std::ffi::OsString],
        fact: WorkspaceDirtyFact,
        prefix: usize,
    ) {
        self.insert_with_limits(
            parts,
            fact,
            prefix,
            WORKSPACE_PENDING_CHILDREN,
            WORKSPACE_PENDING_CHILDREN,
        );
    }

    pub(crate) fn insert_with_limits(
        &mut self,
        parts: &[std::ffi::OsString],
        mut fact: WorkspaceDirtyFact,
        prefix: usize,
        root_children_limit: usize,
        descendant_children_limit: usize,
    ) {
        // A direct namespace event landing on a scratch node itself (create,
        // remove, rename, or ambiguous Any/Other) marks `scratch_namespace_event`
        // before merging or returning on an already-collapsed node, so drain
        // never canonicalizes collapsed pre-retarget descendant writes to a new
        // link target. Metadata/data notifications on the link itself (such as
        // `Modify(Metadata(Permissions))`) cannot retarget the link and keep
        // stable-alias routing intact. Ancestor nodes see non-empty `parts` and
        // remain unmarked.
        if parts.is_empty()
            && fact.scratch_alias_only
            && is_scratch_namespace_event_kind(fact.raw_kind)
        {
            fact.scratch_namespace_event = true;
        }
        match &mut self.summary {
            Some(summary) => summary.merge(fact),
            None => self.summary = Some(fact),
        }
        if self.subtree {
            if !parts.is_empty() && fact.scratch_alias_only {
                if let Some(summary) = &mut self.summary {
                    summary.scratch_collapsed = true;
                }
            }
            self.terminal = self.summary.map(|mut fact| {
                fact.kind = WorkspaceFileChangeKind::Subtree;
                fact
            });
            self.has_scratch_collapse = self.terminal.is_some_and(|fact| fact.scratch_collapsed);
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
        if !self.children.contains_key(head) && self.children.len() >= root_children_limit {
            self.collapse(prefix);
            return;
        }
        self.children
            .entry(head.clone())
            .or_default()
            .insert_with_limits(
                tail,
                fact,
                prefix + head.len() * 2 + 1,
                descendant_children_limit,
                descendant_children_limit,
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

#[derive(Clone, Copy)]
pub(crate) struct ScratchOverflowSummary {
    pub(crate) first: EngramWatcherArrival,
    pub(crate) last: EngramWatcherArrival,
}

impl ScratchOverflowSummary {
    fn record(&mut self, arrival: EngramWatcherArrival) {
        if arrival.order < self.first.order {
            self.first = arrival;
        }
        if arrival.order > self.last.order {
            self.last = arrival;
        }
    }
}

#[derive(Default)]
pub(crate) struct WorkspacePendingChanges {
    pub(crate) root: WorkspaceDirtyNode,
    // Separate per-watched-root bounded tries for root-level `.tmp/` paths
    // observed only while Engram checks are active, keyed by the deepest
    // matched watched root so `.tmp/` churn in one repository never evicts
    // real source paths or collapses a watched nested worktree's `.tmp/`.
    pub(crate) scratch_roots: BTreeMap<PathBuf, WorkspaceDirtyNode>,
    pub(crate) scratch_total_nodes: usize,
    pub(crate) scratch_total_bytes: usize,
    scratch_collapsed_any: bool,
    scratch_overflow_summary: Option<ScratchOverflowSummary>,
    pub(crate) watch_roots: Vec<PathBuf>,
    pub(crate) live_watch_roots: Option<Arc<Mutex<WorkspaceWatchLiveRoots>>>,
    pub(crate) has_active_engram_checks: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) oldest: Option<std::time::Instant>,
    pub(crate) newest: Option<std::time::Instant>,
    last_error_log: Option<std::time::Instant>,
}

impl WorkspacePendingChanges {
    pub(crate) fn ingest(
        &mut self,
        result: notify::Result<NotifyEvent>,
        arrival: EngramWatcherArrival,
        now: std::time::Instant,
    ) {
        let observation = result.as_ref().ok().map(WorkspaceWatchObservation::capture);
        self.ingest_observed(result, arrival, now, observation);
    }

    pub(super) fn ingest_observed(
        &mut self,
        result: notify::Result<NotifyEvent>,
        arrival: EngramWatcherArrival,
        now: std::time::Instant,
        observation: Option<WorkspaceWatchObservation>,
    ) {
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
                    let active_checks = self
                        .has_active_engram_checks
                        .as_ref()
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
                    for path in &event.paths {
                        let class = if path.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES {
                            WorkspaceEventClass::Observe
                        } else {
                            workspace_file_event_classification(
                                path,
                                &self.watch_roots,
                                &live_roots,
                            )
                        };
                        match class {
                            WorkspaceEventClass::Observe => {
                                let normalized = normalize_user_facing_path(path);
                                self.insert(
                                    path,
                                    WorkspaceDirtyFact {
                                        kind,
                                        covers_watched_root: kind
                                            == WorkspaceFileChangeKind::Subtree
                                            && self
                                                .watch_roots
                                                .iter()
                                                .chain(live_roots.iter())
                                                .any(|root| root.starts_with(&normalized)),
                                        scratch_alias_only: false,
                                        scratch_collapsed: false,
                                        scratch_namespace_event: false,
                                        first: arrival,
                                        last: arrival,
                                        raw_kind: Some(event.kind),
                                        observation,
                                    },
                                    now,
                                );
                            }
                            WorkspaceEventClass::RootScratch(matched_root) if active_checks => {
                                self.insert_scratch(
                                    matched_root,
                                    path,
                                    WorkspaceDirtyFact {
                                        kind,
                                        covers_watched_root: false,
                                        scratch_alias_only: true,
                                        scratch_collapsed: false,
                                        scratch_namespace_event: false,
                                        first: arrival,
                                        last: arrival,
                                        raw_kind: Some(event.kind),
                                        observation,
                                    },
                                    now,
                                );
                            }
                            WorkspaceEventClass::RootScratch(_) | WorkspaceEventClass::Ignored => {}
                        }
                    }
                }
            }
            _ => self.insert(
                FsPath::new(""),
                WorkspaceDirtyFact {
                    kind: WorkspaceFileChangeKind::Subtree,
                    covers_watched_root: false,
                    scratch_alias_only: false,
                    scratch_collapsed: false,
                    scratch_namespace_event: false,
                    first: arrival,
                    last: arrival,
                    raw_kind: None,
                    observation,
                },
                now,
            ),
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
        Self::insert_into(
            &mut self.root,
            path,
            fact,
            WORKSPACE_PENDING_NODES,
            WORKSPACE_PENDING_BYTES,
        );
    }

    fn scratch_prefix_bytes(root: &FsPath) -> usize {
        // Account for the full `<watched_root>/.tmp/` path prefix cloned into
        // every drained delivery entry in `take()`.
        root.as_os_str().len() * 2 + 12
    }

    fn scratch_entry_cost(root: &FsPath, node: &WorkspaceDirtyNode) -> (usize, usize) {
        let nodes = node.nodes;
        let bytes = root.as_os_str().len() * 2 + 128 + node.bytes + node.delivery;
        (nodes, bytes)
    }

    fn record_global_scratch_overflow(&mut self, arrival: EngramWatcherArrival) {
        match &mut self.scratch_overflow_summary {
            Some(summary) => summary.record(arrival),
            None => {
                self.scratch_overflow_summary = Some(ScratchOverflowSummary {
                    first: arrival,
                    last: arrival,
                });
            }
        }
        self.scratch_collapsed_any = true;
    }

    fn collapse_largest_scratch_root(&mut self, prefer_other_than: Option<&FsPath>) -> bool {
        let pick = |skip: Option<&FsPath>| {
            self.scratch_roots
                .iter()
                .filter(|(root, node)| {
                    node.nodes > 1 && skip.is_none_or(|avoid| root.as_path() != avoid)
                })
                .max_by_key(|(_, node)| (node.nodes, node.bytes + node.delivery))
                .map(|(root, _)| root.clone())
        };
        let Some(victim) = pick(prefer_other_than).or_else(|| pick(None)) else {
            return false;
        };
        if let Some(node) = self.scratch_roots.get_mut(&victim) {
            let (old_nodes, old_bytes) = Self::scratch_entry_cost(&victim, node);
            node.collapse(Self::scratch_prefix_bytes(&victim));
            let (new_nodes, new_bytes) = Self::scratch_entry_cost(&victim, node);
            self.scratch_total_nodes = self
                .scratch_total_nodes
                .saturating_sub(old_nodes)
                .saturating_add(new_nodes);
            self.scratch_total_bytes = self
                .scratch_total_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
            self.scratch_collapsed_any = true;
            true
        } else {
            false
        }
    }

    fn insert_scratch(
        &mut self,
        watched_root: PathBuf,
        path: &FsPath,
        mut fact: WorkspaceDirtyFact,
        now: std::time::Instant,
    ) {
        let normalized = normalize_user_facing_path(path);
        if !normalized.is_absolute()
            || normalized
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return;
        }
        let Ok(relative) = normalized.strip_prefix(&watched_root) else {
            return;
        };
        self.oldest.get_or_insert(now);
        self.newest = Some(now);
        let initial_prefix = Self::scratch_prefix_bytes(&watched_root);
        if !self.scratch_roots.contains_key(&watched_root) {
            if self.scratch_roots.len() >= WORKSPACE_PENDING_SCRATCH_MAX_ROOTS {
                self.record_global_scratch_overflow(fact.first);
                return;
            }
            let min_entry_nodes = 1usize;
            let min_entry_bytes = watched_root.as_os_str().len() * 2
                + 128
                + std::mem::size_of::<WorkspaceDirtyNode>()
                + initial_prefix
                + std::mem::size_of::<WorkspaceDirtyFact>();
            while self.scratch_total_nodes + min_entry_nodes > WORKSPACE_PENDING_SCRATCH_TOTAL_NODES
                || self.scratch_total_bytes + min_entry_bytes
                    > WORKSPACE_PENDING_SCRATCH_TOTAL_BYTES
            {
                if !self.collapse_largest_scratch_root(None) {
                    self.record_global_scratch_overflow(fact.first);
                    return;
                }
            }
            let fresh = WorkspaceDirtyNode::default();
            let (fresh_nodes, fresh_bytes) = Self::scratch_entry_cost(&watched_root, &fresh);
            self.scratch_roots.insert(watched_root.clone(), fresh);
            self.scratch_total_nodes += fresh_nodes;
            self.scratch_total_bytes += fresh_bytes;
        }
        let mut parts = Vec::new();
        let mut retained_bytes = initial_prefix;
        for part in relative.components().skip(1) {
            retained_bytes += part.as_os_str().len() * 2 + 1;
            if parts.len() >= WORKSPACE_PENDING_DEPTH
                || retained_bytes > WORKSPACE_PENDING_PATH_BYTES
            {
                fact.kind = WorkspaceFileChangeKind::Subtree;
                fact.scratch_collapsed = true;
                break;
            }
            parts.push(part.as_os_str().to_owned());
        }
        let (old_nodes, old_bytes, new_nodes, new_bytes, collapsed) = {
            let target = self
                .scratch_roots
                .get_mut(&watched_root)
                .expect("scratch root inserted above");
            let (old_nodes, old_bytes) = Self::scratch_entry_cost(&watched_root, target);
            Self::insert_parts_into(
                target,
                &parts,
                fact,
                initial_prefix,
                WORKSPACE_PENDING_SCRATCH_CHILDREN,
                WORKSPACE_PENDING_SCRATCH_CHILDREN,
                WORKSPACE_PENDING_SCRATCH_NODES_PER_ROOT,
                WORKSPACE_PENDING_SCRATCH_BYTES_PER_ROOT,
            );
            let (new_nodes, new_bytes) = Self::scratch_entry_cost(&watched_root, target);
            (
                old_nodes,
                old_bytes,
                new_nodes,
                new_bytes,
                target.has_scratch_collapse,
            )
        };
        self.scratch_total_nodes = self
            .scratch_total_nodes
            .saturating_sub(old_nodes)
            .saturating_add(new_nodes);
        self.scratch_total_bytes = self
            .scratch_total_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.scratch_collapsed_any |= collapsed;
        while self.scratch_total_nodes > WORKSPACE_PENDING_SCRATCH_TOTAL_NODES
            || self.scratch_total_bytes > WORKSPACE_PENDING_SCRATCH_TOTAL_BYTES
        {
            if !self.collapse_largest_scratch_root(Some(&watched_root)) {
                break;
            }
        }
    }

    fn insert_into(
        target: &mut WorkspaceDirtyNode,
        path: &FsPath,
        fact: WorkspaceDirtyFact,
        max_nodes: usize,
        max_bytes: usize,
    ) {
        // Only an unplaceable path or backend loss needs a global marker.
        // Long paths retain the deepest bounded ancestor instead.
        if !path.is_absolute()
            || path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            target.insert(&[], fact, 0);
            target.collapse(0);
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
        Self::insert_parts_into(
            target,
            &parts,
            fact,
            0,
            WORKSPACE_PENDING_CHILDREN,
            WORKSPACE_PENDING_CHILDREN,
            max_nodes,
            max_bytes,
        );
    }

    fn insert_parts_into(
        target: &mut WorkspaceDirtyNode,
        parts: &[std::ffi::OsString],
        fact: WorkspaceDirtyFact,
        initial_prefix: usize,
        root_children_limit: usize,
        descendant_children_limit: usize,
        max_nodes: usize,
        max_bytes: usize,
    ) {
        target.insert_with_limits(
            parts,
            fact,
            initial_prefix,
            root_children_limit,
            descendant_children_limit,
        );
        let (nodes, bytes) = target.usage();
        if nodes > max_nodes || bytes + target.delivery_bytes(initial_prefix) > max_bytes {
            let depth = target
                .collapse_candidate(
                    parts,
                    nodes.saturating_sub(max_nodes),
                    (bytes + target.delivery).saturating_sub(max_bytes),
                    initial_prefix,
                )
                .expect("root collapse always fits the budget");
            target.collapse_at(&parts[..depth], initial_prefix);
        }
    }

    fn scratch_early_drain_due(&self) -> bool {
        self.scratch_collapsed_any
            || self.scratch_roots.len() >= WORKSPACE_PENDING_SCRATCH_ROOTS_EARLY_DRAIN
            || self.scratch_total_nodes >= WORKSPACE_PENDING_SCRATCH_EARLY_DRAIN_NODES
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
        self.scratch_early_drain_due()
            || self
                .oldest
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
            || self
                .newest
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(250))
    }

    pub(crate) fn take(&mut self) -> Vec<(PathBuf, WorkspaceDirtyFact)> {
        self.oldest = None;
        self.newest = None;
        self.scratch_total_nodes = 0;
        self.scratch_total_bytes = 0;
        self.scratch_collapsed_any = false;
        let overflow = self.scratch_overflow_summary.take();
        let mut out = Vec::new();
        std::mem::take(&mut self.root).drain(&mut PathBuf::new(), &mut out);
        for (watched_root, node) in std::mem::take(&mut self.scratch_roots) {
            let mut scratch_base = watched_root.join(".tmp");
            node.drain(&mut scratch_base, &mut out);
        }
        if let Some(overflow) = overflow {
            out.push((
                PathBuf::new(),
                WorkspaceDirtyFact {
                    kind: WorkspaceFileChangeKind::Subtree,
                    covers_watched_root: false,
                    scratch_alias_only: true,
                    scratch_collapsed: true,
                    scratch_namespace_event: false,
                    first: overflow.first,
                    last: overflow.last,
                    raw_kind: None,
                    observation: None,
                },
            ));
        }
        out
    }
}

#[cfg(test)]
mod workspace_pending_tests {
    use super::*;

    fn fact(order: u64) -> WorkspaceDirtyFact {
        let arrival = EngramWatcherArrival {
            order,
            at: std::time::SystemTime::UNIX_EPOCH,
        };
        WorkspaceDirtyFact {
            kind: WorkspaceFileChangeKind::Modified,
            covers_watched_root: false,
            scratch_alias_only: false,
            scratch_collapsed: false,
            scratch_namespace_event: false,
            first: arrival,
            last: arrival,
            raw_kind: None,
            observation: None,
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
                fact(1).first,
                now,
            );
            let batch = pending.take();
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].0, source);
            for child in ["target", "dist", "node_modules", ".git"] {
                pending.ingest(
                    Ok(
                        NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                            .add_path(root.join(child).join("generated")),
                    ),
                    fact(2).first,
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
                fact(3).first,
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
                fact(4).first,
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
            fact(1).first,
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
        for (i, path) in paths.iter().enumerate() {
            pending.insert(path, fact(i as u64 + 1), now);
            let (nodes, bytes) = pending.root.usage();
            assert!(nodes <= WORKSPACE_PENDING_NODES);
            assert!(bytes <= WORKSPACE_PENDING_BYTES);
        }
        let batch = pending.take();
        for path in paths {
            assert!(batch.iter().any(|(covered, f)| covered == &path
                || f.kind == WorkspaceFileChangeKind::Subtree && path.starts_with(covered)));
        }
        assert!(batch.iter().any(|(_, f)| f.last.order == 20000));
    }

    #[test]
    fn repeats_preserve_interval_and_never_postpone_oldest_deadline() {
        let mut pending = WorkspacePendingChanges::default();
        let path = std::env::current_dir().unwrap().join("src/file.rs");
        let now = std::time::Instant::now();
        for i in 0..11 {
            pending.insert(&path, fact(i + 1), now + Duration::from_millis(i * 100));
        }
        assert!(pending.due(now + Duration::from_secs(1)));
        let batch = pending.take();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].1.first.order, 1);
        assert_eq!(batch[0].1.last.order, 11);
        assert!(!pending.due(now + Duration::from_secs(3)));
    }

    #[test]
    fn ingest_create_then_delete_keeps_one_modified_fact_and_arrival_interval() {
        // No disk entry survives this pair; notifications still describe a
        // real write interval, rather than being cancelled as a no-op.
        let path = PathBuf::from(if cfg!(windows) {
            "C:/transient-fixture/file.rs"
        } else {
            "/transient-fixture/file.rs"
        });
        let now = std::time::Instant::now();
        let first = EngramWatcherArrival {
            at: std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(41),
            ..fact(41).first
        };
        let last = EngramWatcherArrival {
            at: std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(42),
            ..fact(42).last
        };
        let mut pending = WorkspacePendingChanges::default();
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(path.clone()),
            ),
            first,
            now,
        );
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::File))
                    .add_path(path.clone()),
            ),
            last,
            now + Duration::from_millis(1),
        );
        let batch = pending.take();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, path);
        assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Modified);
        assert_eq!(batch[0].1.first.order, first.order);
        assert_eq!(batch[0].1.first.at, first.at);
        assert_eq!(batch[0].1.last.order, last.order);
        assert_eq!(batch[0].1.last.at, last.at);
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
        for (order, mode, path) in [
            (1, notify::event::RenameMode::From, &old),
            (2, notify::event::RenameMode::To, &new),
        ] {
            pending.ingest(
                Ok(
                    NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Name(
                        mode,
                    )))
                    .add_path(path.clone()),
                ),
                fact(order).first,
                now,
            );
        }
        let batch = pending.take();
        assert_eq!(batch.len(), 2);
        for (path, order) in [(&old, 1), (&new, 2)] {
            let (_, fact) = batch
                .iter()
                .find(|(covered, _)| covered == path)
                .expect("both rename endpoints retained");
            assert_eq!(fact.kind, WorkspaceFileChangeKind::Subtree);
            assert_eq!(fact.first.order, order);
            assert_eq!(fact.last.order, order);
        }
    }

    #[test]
    fn long_paths_keep_the_deepest_bounded_ancestor() {
        let mut pending = WorkspacePendingChanges::default();
        let root = std::env::current_dir().unwrap();
        let now = std::time::Instant::now();
        pending.insert(&root.join("src/a"), fact(1), now);
        pending.insert(&root.join("src2/a"), fact(2), now);
        assert_eq!(pending.take().len(), 2);
        pending.insert(
            &root.join("a".repeat(WORKSPACE_PENDING_PATH_BYTES + 1)),
            fact(3),
            now,
        );
        let batch = pending.take();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, root);
        assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Subtree);
        let deep = (0..WORKSPACE_PENDING_DEPTH + 20)
            .fold(root.clone(), |path, n| path.join(format!("d{n}")));
        pending.insert(&deep, fact(4), now);
        let batch = pending.take();
        assert!(!batch[0].0.as_os_str().is_empty());
        assert!(deep.starts_with(&batch[0].0));
        assert_ne!(deep, batch[0].0);
    }

    #[test]
    fn own_metadata_fact_is_not_replaced_by_descendant_summary() {
        let root = std::env::current_dir().unwrap().join("directory");
        let mut pending = WorkspacePendingChanges::default();
        let mut own = fact(1);
        own.raw_kind = Some(NotifyEventKind::Modify(notify::event::ModifyKind::Any));
        pending.insert(&root, own, std::time::Instant::now());
        let mut child = fact(2);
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
        assert_eq!(own.last.order, 1);
    }

    #[test]
    fn byte_budget_does_not_widen_a_deeper_path_in_another_root() {
        let root = std::env::current_dir().unwrap();
        let isolated =
            root.join("isolated-root/one/two/three/four/five/six/seven/eight/nine/source.rs");
        let burst = root.join("burst-root/src");
        let mut pending = WorkspacePendingChanges::default();
        let now = std::time::Instant::now();
        pending.insert(&isolated, fact(1), now);
        // Fewer than CHILDREN siblings at every level: widening here must
        // come from the total byte budget, not the per-node child limit.
        let paths: Vec<_> = (0..3000)
            .map(|n| burst.join(format!("d{}/f{}.rs", n / 48, n % 48)))
            .collect();
        for (n, path) in paths.iter().enumerate() {
            pending.insert(path, fact(n as u64 + 2), now);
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
        assert_eq!(isolated_fact.first.order, 1);
        assert_eq!(isolated_fact.last.order, 1);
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
        pending.insert(&b, fact(1), now);
        let paths: Vec<_> = (0..3000)
            .map(|n| a.join(format!("d{}/f{}", n / 50, n % 50)))
            .collect();
        for (n, path) in paths.iter().enumerate() {
            pending.insert(path, fact(n as u64 + 2), now);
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
            pending.ingest(Ok(NotifyEvent::new(kind)), fact(1).first, now);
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
            fact(1).first,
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
            fact(2).first,
            now,
        );
        assert_eq!(pending.take()[0].1.kind, WorkspaceFileChangeKind::Subtree);
        pending.ingest(Err(notify::Error::generic("overflow")), fact(3).first, now);
        let batch = pending.take();
        assert!(batch[0].0.as_os_str().is_empty());
        assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Subtree);
    }
}
