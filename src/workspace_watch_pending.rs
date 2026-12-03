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
const WORKSPACE_PENDING_SCRATCH_EARLY_DRAIN_COOLDOWN: Duration = Duration::from_millis(250);
const WORKSPACE_PENDING_SCRATCH_CONFIRMED_ALIASES_MAX: usize = 64;
const WORKSPACE_PENDING_SCRATCH_UNRESOLVED_MAX: usize = 256;
const WORKSPACE_PENDING_SCRATCH_UNRESOLVED_EARLY_DRAIN: usize = 64;
const WORKSPACE_PENDING_SCRATCH_MISSING_MAX: usize = 1024;
const WORKSPACE_PENDING_SCRATCH_MISSING_ANCESTORS_MAX: usize = 1024;
const WORKSPACE_PENDING_SCRATCH_MISSING_EARLY_DRAIN: usize = 128;
const WORKSPACE_PENDING_SCRATCH_PLAIN_PREFIX_CAP: usize = 2048;
const WORKSPACE_PENDING_SCRATCH_PLAIN_FILES_CAP: usize = 2048;
const WORKSPACE_PENDING_SCRATCH_RETARGET_LOG_CAP: usize = 2048;
const WORKSPACE_PENDING_CHILDREN: usize = 64;
const WORKSPACE_PENDING_DEPTH: usize = 64;
pub(crate) const WORKSPACE_PENDING_PATH_BYTES: usize = 16 * 1024;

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

pub(super) fn is_scratch_namespace_event_kind(raw_kind: Option<NotifyEventKind>) -> bool {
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
    // Set when delivery-time scratch inspection already canonicalized a
    // confirmed `.tmp/` symlink/junction onto its target path inside a watched
    // root at ingress time, so drain forwards the captured target directly even
    // if the link is later retargeted or `.tmp` collapses before drain.
    pub(crate) scratch_resolved_target: bool,
    // Set when delivery-time scratch inspection already verified that this
    // `.tmp/` path traversed no symlink/reparse point on disk, so drain skips
    // redundant `symlink_metadata` calls and cannot retroactively resolve it
    // through a link created later in the same drain window.
    pub(crate) scratch_plain_verified: bool,
    // Set when bounded scratch coalescing dropped descendant path detail
    // (at `<root>/.tmp` or any scratch descendant) so drain can emit an
    // explicit scoped observation-loss diagnostic without fabricating writes.
    pub(crate) scratch_collapsed: bool,
    // Set when a direct namespace event (create, remove, rename, or ambiguous
    // Any/Other) landed on this node itself (ordinary or scratch). Preserved
    // across `merge()` even when `raw_kind` clears, so per-batch metadata
    // caching never trusts a cached plain-dir answer for a replaced ancestor,
    // and drain never canonicalizes collapsed pre-retarget scratch writes onto
    // a new link target.
    pub(crate) namespace_event: bool,
    // Independent latest arrival per event shape, preserved across `merge()`
    // even when `raw_kind` clears:
    // - `scratch_preserve_leaf_last`: explicit namespace/metadata events
    //   (`Create`, `Remove`, `Modify(Name|Metadata)`, `Any`, `Other`), which
    //   always preserve the nested leaf in its resolved parent directory.
    // - `scratch_modify_any_last`: ambiguous `Modify(Any)`, which preserves
    //   nested directory/dangling links and follows live file symlinks.
    // - `scratch_data_write_last`: explicit `Modify(Data(_))`, which follows
    //   nested links to their target.
    pub(crate) scratch_preserve_leaf_last: Option<EngramWatcherArrival>,
    pub(crate) scratch_modify_any_last: Option<EngramWatcherArrival>,
    pub(crate) scratch_data_write_last: Option<EngramWatcherArrival>,
    // Set on unresolved scratch paths that failed with `AccessOrIoError` (not
    // ordinary `NotFound`).
    pub(crate) scratch_from_access_error: bool,
    // Set when a later namespace/reparse event touched an ancestor of this
    // unresolved path (or a namespace event touched a data-written leaf itself)
    // in the same drain window, so drain settles via observation loss instead
    // of resolving through a replacement target.
    pub(crate) scratch_ancestor_retargeted: bool,
    // Set when a later `Modify(Any)` landed on the exact unresolved leaf path
    // itself (Windows `FSCTL_SET_REPARSE_POINT` on a direct file link): if the
    // leaf clears to plain/`NotFound` at drain it still drops without false
    // fencing, while if it is a `ConfirmedLink` at drain it settles via
    // observation loss instead of attributing the earlier write to the new target.
    pub(crate) scratch_leaf_modify_any_retargeted: bool,
    // Monotonic sequence number in `WorkspaceScratchRetargetLog` snapshotted
    // when this unresolved scratch probe started (merged by keeping the earliest
    // sequence). Drain checks only paths along the resolved hop chain against
    // log entries with `seq > scratch_unresolved_retarget_seq`.
    pub(crate) scratch_unresolved_retarget_seq: u64,
    // Component count of the watched root that matched this `RootScratch` path
    // at ingress (0 for non-scratch facts), so drain recovers the exact ingress
    // root even if the root closed before drain and the path contains a nested
    // `.tmp` segment (e.g. `A/.tmp/outer/.tmp/file`).
    pub(crate) scratch_ingress_root_components: u16,
    // Component depth of the component whose delivery-time `symlink_metadata`
    // probe hit `AccessOrIoError` (or the `link_component` whose resolution
    // failed; 0 for non-access-error facts). Components strictly above this
    // depth were already proven plain at delivery time, while this component
    // and deeper uninspected components must treat `Modify(Any)` (such as
    // Windows `FSCTL_DELETE_REPARSE_POINT` turning a junction plain in place)
    // as a retarget even if drain later observes a plain path.
    pub(crate) scratch_failed_component_depth: u16,
    // Set on an overflowed `MissingIntermediate` first-missing ancestor marker:
    // if still `NotFound` at drain, vanished plain temp churn stays unfenced;
    // if it now exists (link or recreated dir) or errors, drain emits GlobalLoss.
    pub(crate) scratch_missing_overflow_ancestor: bool,
    pub(crate) first: EngramWatcherArrival,
    pub(crate) last: EngramWatcherArrival,
    pub(crate) raw_kind: Option<NotifyEventKind>,
    pub(crate) observation: Option<WorkspaceWatchObservation>,
}

fn merge_latest_arrival(dst: &mut Option<EngramWatcherArrival>, src: Option<EngramWatcherArrival>) {
    if let Some(next) = src {
        if dst.is_none_or(|cur| next.order > cur.order) {
            *dst = Some(next);
        }
    }
}

impl WorkspaceDirtyFact {
    pub(crate) fn merge(&mut self, other: Self) {
        self.kind = merge_workspace_file_change_kind(self.kind, other.kind);
        self.covers_watched_root |= other.covers_watched_root;
        self.scratch_alias_only &= other.scratch_alias_only;
        self.scratch_resolved_target &= other.scratch_resolved_target;
        self.scratch_plain_verified &= other.scratch_plain_verified;
        self.scratch_collapsed |= other.scratch_collapsed;
        self.namespace_event |= other.namespace_event;
        merge_latest_arrival(
            &mut self.scratch_preserve_leaf_last,
            other.scratch_preserve_leaf_last,
        );
        merge_latest_arrival(
            &mut self.scratch_modify_any_last,
            other.scratch_modify_any_last,
        );
        merge_latest_arrival(
            &mut self.scratch_data_write_last,
            other.scratch_data_write_last,
        );
        self.scratch_from_access_error |= other.scratch_from_access_error;
        self.scratch_ancestor_retargeted |= other.scratch_ancestor_retargeted;
        self.scratch_leaf_modify_any_retargeted |= other.scratch_leaf_modify_any_retargeted;
        self.scratch_unresolved_retarget_seq = self
            .scratch_unresolved_retarget_seq
            .min(other.scratch_unresolved_retarget_seq);
        self.scratch_ingress_root_components = match (
            self.scratch_ingress_root_components,
            other.scratch_ingress_root_components,
        ) {
            (0, b) => b,
            (a, 0) => a,
            (a, b) => a.min(b),
        };
        self.scratch_failed_component_depth = match (
            self.scratch_failed_component_depth,
            other.scratch_failed_component_depth,
        ) {
            (0, b) => b,
            (a, 0) => a,
            (a, b) => a.min(b),
        };
        self.scratch_missing_overflow_ancestor &= other.scratch_missing_overflow_ancestor;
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
        // A direct namespace event landing on a node itself (create, remove,
        // rename, or ambiguous Any/Other) marks `namespace_event` before
        // merging or returning on an already-collapsed node, so ancestor
        // metadata caching never reuses a plain-dir answer across a possible
        // replacement and drain never canonicalizes collapsed pre-retarget
        // descendant writes onto a new link target. Metadata/data notifications
        // on a link itself (such as `Modify(Metadata(Permissions))`) cannot
        // retarget it. Ancestor nodes see non-empty `parts` and remain unmarked.
        if parts.is_empty() && is_scratch_namespace_event_kind(fact.raw_kind) {
            fact.namespace_event = true;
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

pub(crate) struct DeliveredScratchEvent {
    pub(crate) watched_root: PathBuf,
    pub(crate) path: PathBuf,
    pub(crate) fact: WorkspaceDirtyFact,
}

/// Bounded path-scoped retarget bucket for either tracked (`Observe` +
/// `RootScratch`) or hard-ignored (`Ignored`, e.g. `target/`) paths.
/// Overflow can optionally be scoped to a hard-ignored subtree root (such as
/// `P/target`), so overflow under `P/target` remains relevant to ANY resolved
/// hop inside `P/target/...` even if a nested worktree `P/target/X` reopens
/// before drain, while never affecting paths outside `P/target`.
#[derive(Clone, Default)]
struct ScratchRetargetBucket {
    namespace_paths: BTreeMap<String, u64>,
    namespace_overflow_roots: BTreeMap<String, u64>,
    namespace_overflow_seq: u64,
    modify_any_paths: BTreeMap<String, u64>,
    modify_any_overflow_roots: BTreeMap<String, u64>,
    modify_any_overflow_seq: u64,
}

impl ScratchRetargetBucket {
    fn record(
        &mut self,
        folded: String,
        seq: u64,
        is_namespace: bool,
        overflow_scope_root: Option<&FsPath>,
    ) {
        let record_scoped_overflow =
            |roots: &mut BTreeMap<String, u64>, global_overflow: &mut u64| {
                if let Some(scope_root) = overflow_scope_root {
                    let scope_key = engram_path_key(&normalize_user_facing_path(scope_root));
                    if !scope_key.is_empty() && scope_key.len() <= WORKSPACE_PENDING_PATH_BYTES {
                        if let Some(existing) = roots.get_mut(&scope_key) {
                            *existing = seq;
                            return;
                        }
                        if roots.len() < WORKSPACE_PENDING_SCRATCH_MAX_ROOTS {
                            roots.insert(scope_key, seq);
                            return;
                        }
                    }
                }
                *global_overflow = seq;
            };
        if folded.is_empty() || folded.len() > WORKSPACE_PENDING_PATH_BYTES {
            if is_namespace {
                record_scoped_overflow(
                    &mut self.namespace_overflow_roots,
                    &mut self.namespace_overflow_seq,
                );
            } else {
                record_scoped_overflow(
                    &mut self.modify_any_overflow_roots,
                    &mut self.modify_any_overflow_seq,
                );
            }
            return;
        }
        let (map, overflow_roots, global_overflow) = if is_namespace {
            (
                &mut self.namespace_paths,
                &mut self.namespace_overflow_roots,
                &mut self.namespace_overflow_seq,
            )
        } else {
            (
                &mut self.modify_any_paths,
                &mut self.modify_any_overflow_roots,
                &mut self.modify_any_overflow_seq,
            )
        };
        if let Some(existing) = map.get_mut(&folded) {
            *existing = seq;
        } else if map.len() < WORKSPACE_PENDING_SCRATCH_RETARGET_LOG_CAP {
            map.insert(folded, seq);
        } else {
            record_scoped_overflow(overflow_roots, global_overflow);
        }
    }

    fn record_overflow(&mut self, seq: u64) {
        self.namespace_overflow_seq = seq;
        self.modify_any_overflow_seq = seq;
    }

    fn clear_entries(&mut self) {
        self.namespace_paths.clear();
        self.namespace_overflow_roots.clear();
        self.modify_any_paths.clear();
        self.modify_any_overflow_roots.clear();
    }

    fn prune_through(&mut self, min_outstanding_seq: u64) {
        self.namespace_paths
            .retain(|_, &mut seq| seq > min_outstanding_seq);
        self.namespace_overflow_roots
            .retain(|_, &mut seq| seq > min_outstanding_seq);
        self.modify_any_paths
            .retain(|_, &mut seq| seq > min_outstanding_seq);
        self.modify_any_overflow_roots
            .retain(|_, &mut seq| seq > min_outstanding_seq);
    }

    fn overflow_roots_cover(roots: &BTreeMap<String, u64>, folded: &str, since_seq: u64) -> bool {
        if folded.is_empty() || roots.is_empty() {
            return false;
        }
        roots.iter().any(|(root_key, &seq)| {
            seq > since_seq
                && (folded == root_key
                    || folded
                        .strip_prefix(root_key.as_str())
                        .is_some_and(|rest| rest.starts_with('/')))
        })
    }

    fn has_exact_namespace_since(&self, folded: &str, since_seq: u64) -> bool {
        if folded.is_empty() || self.namespace_paths.is_empty() {
            return false;
        }
        self.namespace_paths
            .get(folded)
            .is_some_and(|&seq| seq > since_seq)
    }

    fn has_namespace_since(&self, folded: &str, since_seq: u64) -> bool {
        if self.namespace_overflow_seq > since_seq
            || Self::overflow_roots_cover(&self.namespace_overflow_roots, folded, since_seq)
        {
            return true;
        }
        self.has_exact_namespace_since(folded, since_seq)
    }

    fn has_exact_modify_any_since(&self, folded: &str, since_seq: u64) -> bool {
        if folded.is_empty() || self.modify_any_paths.is_empty() {
            return false;
        }
        self.modify_any_paths
            .get(folded)
            .is_some_and(|&seq| seq > since_seq)
    }

    fn has_modify_any_since(&self, folded: &str, since_seq: u64) -> bool {
        if self.modify_any_overflow_seq > since_seq
            || Self::overflow_roots_cover(&self.modify_any_overflow_roots, folded, since_seq)
        {
            return true;
        }
        self.has_exact_modify_any_since(folded, since_seq)
    }

    fn has_any_since(&self, folded: &str, since_seq: u64) -> bool {
        self.has_namespace_since(folded, since_seq) || self.has_modify_any_since(folded, since_seq)
    }
}

/// Bounded path-scoped retarget log active ONLY while unresolved scratch paths
/// are queued or draining. Partitions `Observe`/`RootScratch` (`tracked`) from
/// `Ignored` (`ignored`, e.g. `target/` build churn, whose overflow is scoped
/// to each hard-ignored subtree root like `P/target`) and prunes entries at or
/// below the minimum outstanding unresolved sequence on every drain boundary,
/// so sustained `target/` churn never saturates `tracked` into false GlobalLoss
/// while symlink chains traversing an `Ignored` directory (even if a nested
/// worktree inside `P/target` later reopens) remain sound.
#[derive(Clone, Default)]
pub(crate) struct WorkspaceScratchRetargetLog {
    seq: u64,
    tracked: ScratchRetargetBucket,
    ignored: ScratchRetargetBucket,
}

impl WorkspaceScratchRetargetLog {
    fn key_for_path(path: &FsPath) -> String {
        engram_path_key(&normalize_user_facing_path(path))
    }

    pub(crate) fn current_seq(&self) -> u64 {
        self.seq
    }

    pub(crate) fn record(
        &mut self,
        normalized: &FsPath,
        is_namespace: bool,
        is_ignored: bool,
        ignored_overflow_scope_root: Option<&FsPath>,
    ) {
        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        let folded = Self::key_for_path(normalized);
        if is_ignored {
            self.ignored
                .record(folded, seq, is_namespace, ignored_overflow_scope_root);
        } else {
            self.tracked.record(folded, seq, is_namespace, None);
        }
    }

    pub(crate) fn record_overflow(&mut self) {
        self.seq = self.seq.saturating_add(1);
        self.tracked.record_overflow(self.seq);
        self.ignored.record_overflow(self.seq);
    }

    pub(crate) fn clear_entries(&mut self) {
        self.tracked.clear_entries();
        self.ignored.clear_entries();
    }

    pub(crate) fn prune_through(&mut self, min_outstanding_seq: u64) {
        self.tracked.prune_through(min_outstanding_seq);
        self.ignored.prune_through(min_outstanding_seq);
    }

    #[cfg(test)]
    pub(crate) fn tracked_entry_count(&self) -> usize {
        self.tracked.namespace_paths.len() + self.tracked.modify_any_paths.len()
    }

    pub(crate) fn has_namespace_since(&self, path: &FsPath, since_seq: u64) -> bool {
        let folded = Self::key_for_path(path);
        self.tracked.has_namespace_since(&folded, since_seq)
            || self.ignored.has_namespace_since(&folded, since_seq)
    }

    pub(crate) fn has_any_since(&self, path: &FsPath, since_seq: u64) -> bool {
        let folded = Self::key_for_path(path);
        self.tracked.has_any_since(&folded, since_seq)
            || self.ignored.has_any_since(&folded, since_seq)
    }

    pub(crate) fn any_namespace_on_path_or_ancestors_since(
        &self,
        path: &FsPath,
        since_seq: u64,
        include_leaf: bool,
    ) -> bool {
        if self.tracked.namespace_overflow_seq > since_seq
            || self.ignored.namespace_overflow_seq > since_seq
        {
            return true;
        }
        let normalized = normalize_user_facing_path(path);
        let mut cursor = if include_leaf {
            Some(normalized.as_path())
        } else {
            normalized.parent()
        };
        while let Some(dir) = cursor {
            if !dir.as_os_str().is_empty() {
                let folded = Self::key_for_path(dir);
                if self.tracked.has_namespace_since(&folded, since_seq)
                    || self.ignored.has_namespace_since(&folded, since_seq)
                {
                    return true;
                }
            }
            cursor = dir.parent();
        }
        false
    }

    /// Checks a lexical scratch path whose delivery-time metadata inspection
    /// hit `AccessOrIoError` at `failed_component_depth`:
    /// - Components strictly above `failed_component_depth` were already proven
    ///   plain at delivery time and check namespace events only (never Windows
    ///   plain-parent `Modify(Any)` noise).
    /// - The failed component itself and deeper uninspected components check
    ///   BOTH namespace and `Modify(Any)` events (catching in-place Windows
    ///   `FSCTL_DELETE_REPARSE_POINT` turning a junction plain).
    /// - Both `tracked` and `ignored` (whose overflow is scoped to each
    ///   overflowed hard-ignored subtree root such as `P/target`) are checked
    ///   independent of drain-time watch-root reclassification.
    pub(crate) fn any_on_unverified_access_error_path_since(
        &self,
        path: &FsPath,
        since_seq: u64,
        failed_component_depth: u16,
        include_leaf: bool,
    ) -> bool {
        if self.tracked.namespace_overflow_seq > since_seq
            || self.tracked.modify_any_overflow_seq > since_seq
            || self.ignored.namespace_overflow_seq > since_seq
            || self.ignored.modify_any_overflow_seq > since_seq
        {
            return true;
        }
        let normalized = normalize_user_facing_path(path);
        let effective_failed_depth = if failed_component_depth == 0 {
            1usize
        } else {
            usize::from(failed_component_depth)
        };
        let components: Vec<_> = normalized.components().collect();
        let total = components.len();
        let mut prefix = PathBuf::new();
        for (idx, component) in components.into_iter().enumerate() {
            prefix.push(component.as_os_str());
            let depth = idx + 1;
            let is_leaf = depth == total;
            if is_leaf && !include_leaf {
                continue;
            }
            if prefix.as_os_str().is_empty() {
                continue;
            }
            let folded = Self::key_for_path(&prefix);
            if depth >= effective_failed_depth {
                if self.tracked.has_any_since(&folded, since_seq)
                    || self.ignored.has_any_since(&folded, since_seq)
                {
                    return true;
                }
            } else if self.tracked.has_namespace_since(&folded, since_seq)
                || self.ignored.has_namespace_since(&folded, since_seq)
            {
                return true;
            }
        }
        false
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
    // Confirmed aliased scratch target paths resolved at delivery time outside
    // the pending mutex, capped to prevent unbounded growth while staying
    // immune to plain `.tmp/` churn, trie collapse, and pre-drain link retargets.
    scratch_confirmed_aliases: BTreeMap<PathBuf, WorkspaceDirtyFact>,
    // Indeterminate scratch paths whose delivery-time metadata probe hit a
    // non-NotFound I/O or access error (e.g. PermissionDenied / sharing
    // violation on an intermediate dir or data-written leaf). Indexed by folded
    // `engram_path_key` for O(log N + k) prefix retarget marking while storing
    // exact native `PathBuf`s verbatim (never ancestor-compacted) and
    // overflowing past `WORKSPACE_PENDING_SCRATCH_UNRESOLVED_MAX` into global
    // observation loss.
    scratch_unresolved_paths: BTreeMap<String, BTreeMap<PathBuf, WorkspaceDirtyFact>>,
    scratch_unresolved_path_count: usize,
    scratch_unresolved_overflow_summary: Option<WorkspaceDirtyFact>,
    // Bounded collapse-rescue copy of exact `MissingIntermediate` (`NotFound`)
    // paths indexed by folded `engram_path_key` for O(log N + k) prefix
    // retarget marking. Past 1,024 entries, overflow records unique
    // `first_missing_component` ancestors (up to 1,024) checked once at drain.
    scratch_unresolved_missing: BTreeMap<String, BTreeMap<PathBuf, WorkspaceDirtyFact>>,
    scratch_unresolved_missing_count: usize,
    scratch_missing_overflow_ancestors: BTreeMap<PathBuf, WorkspaceDirtyFact>,
    scratch_missing_overflow_summary: Option<WorkspaceDirtyFact>,
    // Path-scoped retarget log active only while unresolved scratch paths are
    // queued or currently draining, so cross-root scratch retargets, resolved
    // non-scratch retargets, and post-`take_at` retargets are caught along the
    // exact resolved hop chain with zero false fencing of unrelated repos.
    pub(super) scratch_retarget_log: WorkspaceScratchRetargetLog,
    // Active in-flight drains: `drain_id -> (min_seq, folded_unverified_roots, roots_overflow)`
    // across unverified scratch entries in that batch, so stale log entries can
    // be pruned at every drain boundary and `Ignored`-classified events overlapping
    // a closed nested worktree's unverified scratch root are promoted into `tracked`
    // independent of `ignored`-bucket overflow or later worktree reopening.
    scratch_in_flight_drains: BTreeMap<u64, (u64, Vec<String>, bool)>,
    scratch_next_drain_id: u64,
    scratch_unverified_trie_min_seq: Option<u64>,
    scratch_queued_unverified_roots: BTreeSet<String>,
    scratch_queued_unverified_roots_overflow: bool,
    scratch_confirmed_alias_overflow_roots: BTreeMap<PathBuf, WorkspaceDirtyFact>,
    // Bounded per-drain-window memo of confirmed plain (non-link, non-reparse)
    // scratch DIRECTORY prefixes only (never leaf files), indexed by folded
    // `engram_path_key` for O(log N + k) prefix range invalidation while storing
    // exact native `PathBuf`s for case-sensitive reuse safety on Windows/macOS.
    pub(super) scratch_plain_prefixes: BTreeMap<String, BTreeSet<PathBuf>>,
    pub(crate) scratch_plain_prefix_count: usize,
    // Separate bounded per-drain-window memo of confirmed plain (non-link,
    // non-reparse) leaf files so sustained duplicate writes to the same plain
    // files incur O(unique files) syscalls without ever starving directory
    // prefix capacity in `scratch_plain_prefixes`.
    pub(super) scratch_plain_files: BTreeMap<String, BTreeSet<PathBuf>>,
    pub(crate) scratch_plain_file_count: usize,
    pub(super) scratch_plain_prefix_generation: u64,
    pub(crate) scratch_total_nodes: usize,
    pub(crate) scratch_total_bytes: usize,
    scratch_collapsed_any: bool,
    scratch_overflow_summary: Option<ScratchOverflowSummary>,
    pub(crate) watch_roots: Vec<PathBuf>,
    pub(crate) live_watch_roots: Option<Arc<Mutex<WorkspaceWatchLiveRoots>>>,
    pub(crate) has_active_engram_checks: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) oldest: Option<std::time::Instant>,
    pub(crate) newest: Option<std::time::Instant>,
    last_scratch_early_drain: Option<std::time::Instant>,
    last_error_log: Option<std::time::Instant>,
}

impl WorkspacePendingChanges {
    pub(crate) fn scratch_retarget_tracking_active(&self) -> bool {
        self.scratch_unresolved_path_count > 0
            || self.scratch_unresolved_missing_count > 0
            || self.scratch_unverified_trie_min_seq.is_some()
            || !self.scratch_in_flight_drains.is_empty()
    }

    fn record_queued_unverified_root(&mut self, root: &FsPath) {
        if self.scratch_queued_unverified_roots_overflow {
            return;
        }
        // Track `<watched_root>/.tmp` (not `<watched_root>` itself) so
        // unrelated `<watched_root>/target/...` build churn never overlaps
        // while removals/retargets of `<watched_root>/.tmp/...`,
        // `<watched_root>`, or any covering ancestor (such as `P/target`) DO
        // overlap and get promoted into `tracked`.
        let folded = engram_path_key(&root.join(".tmp"));
        if folded.is_empty() || folded.len() > WORKSPACE_PENDING_PATH_BYTES {
            self.scratch_queued_unverified_roots_overflow = true;
            return;
        }
        if self.scratch_queued_unverified_roots.contains(&folded) {
            return;
        }
        if self.scratch_queued_unverified_roots.len() < WORKSPACE_PENDING_SCRATCH_MAX_ROOTS {
            self.scratch_queued_unverified_roots.insert(folded);
        } else {
            self.scratch_queued_unverified_roots_overflow = true;
        }
    }

    fn folded_paths_overlap(a: &str, b: &str) -> bool {
        if a.is_empty() || b.is_empty() {
            return true;
        }
        a == b
            || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
            || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
    }

    fn ignored_event_overlaps_unverified_scratch_root(&self, normalized: &FsPath) -> bool {
        if self.scratch_queued_unverified_roots_overflow
            || self
                .scratch_in_flight_drains
                .values()
                .any(|&(_, _, overflow)| overflow)
        {
            return true;
        }
        let folded = engram_path_key(normalized);
        if folded.is_empty() || folded.len() > WORKSPACE_PENDING_PATH_BYTES {
            return true;
        }
        self.scratch_queued_unverified_roots
            .iter()
            .any(|root| Self::folded_paths_overlap(&folded, root))
            || self.scratch_in_flight_drains.values().any(|(_, roots, _)| {
                roots
                    .iter()
                    .any(|root| Self::folded_paths_overlap(&folded, root))
            })
    }

    fn min_outstanding_retarget_seq(&self) -> Option<u64> {
        let mut min_seq = self.scratch_unverified_trie_min_seq;
        let mut update = |seq: u64| {
            min_seq = Some(min_seq.map_or(seq, |cur| cur.min(seq)));
        };
        for &(seq, _, _) in self.scratch_in_flight_drains.values() {
            update(seq);
        }
        for bucket in self.scratch_unresolved_paths.values() {
            for fact in bucket.values() {
                update(fact.scratch_unresolved_retarget_seq);
            }
        }
        for bucket in self.scratch_unresolved_missing.values() {
            for fact in bucket.values() {
                update(fact.scratch_unresolved_retarget_seq);
            }
        }
        min_seq
    }

    fn prune_retarget_log_if_needed(&mut self) {
        if !self.scratch_retarget_tracking_active() {
            self.scratch_retarget_log.clear_entries();
        } else if let Some(min_seq) = self.min_outstanding_retarget_seq() {
            self.scratch_retarget_log.prune_through(min_seq);
        }
    }

    pub(super) fn finish_in_flight_drain(&mut self, drain_id: u64) {
        self.scratch_in_flight_drains.remove(&drain_id);
        self.prune_retarget_log_if_needed();
    }

    #[cfg(test)]
    pub(crate) fn scratch_retarget_log_tracked_entry_count(&self) -> usize {
        self.scratch_retarget_log.tracked_entry_count()
    }

    #[cfg(test)]
    pub(crate) fn ingest(
        &mut self,
        result: notify::Result<NotifyEvent>,
        arrival: EngramWatcherArrival,
        now: std::time::Instant,
    ) {
        let observation = result.as_ref().ok().map(WorkspaceWatchObservation::capture);
        let _ = self.ingest_observed(result, arrival, now, observation, false);
    }

    pub(super) fn ingest_observed(
        &mut self,
        result: notify::Result<NotifyEvent>,
        arrival: EngramWatcherArrival,
        now: std::time::Instant,
        observation: Option<WorkspaceWatchObservation>,
        defer_scratch: bool,
    ) -> Vec<DeliveredScratchEvent> {
        let mut delivered_scratch = Vec::new();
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
                    let namespace_event_kind = is_scratch_namespace_event_kind(Some(event.kind));
                    let preserve_leaf_event_kind = namespace_event_kind
                        || matches!(
                            event.kind,
                            NotifyEventKind::Modify(notify::event::ModifyKind::Metadata(_))
                        );
                    let modify_any_event_kind = matches!(
                        event.kind,
                        NotifyEventKind::Modify(notify::event::ModifyKind::Any)
                    );
                    let data_write_event_kind = matches!(
                        event.kind,
                        NotifyEventKind::Modify(notify::event::ModifyKind::Data(_))
                    );
                    let scratch_attr_invalidation_kind =
                        preserve_leaf_event_kind || modify_any_event_kind;
                    for path in &event.paths {
                        let class = workspace_file_event_classification(
                            path,
                            &self.watch_roots,
                            &live_roots,
                        );
                        match class {
                            WorkspaceEventClass::Observe => {
                                let normalized = normalize_user_facing_path(path);
                                let covers_root = self
                                    .watch_roots
                                    .iter()
                                    .chain(live_roots.iter())
                                    .any(|root| root.starts_with(&normalized));
                                if (namespace_event_kind || modify_any_event_kind)
                                    && self.scratch_retarget_tracking_active()
                                {
                                    self.scratch_retarget_log.record(
                                        &normalized,
                                        namespace_event_kind,
                                        false,
                                        None,
                                    );
                                }
                                if namespace_event_kind && covers_root {
                                    self.invalidate_scratch_plain_entries(&normalized, true);
                                    self.mark_unresolved_scratch_retargeted(&normalized, true);
                                }
                                self.insert(
                                    path,
                                    WorkspaceDirtyFact {
                                        kind,
                                        covers_watched_root: kind
                                            == WorkspaceFileChangeKind::Subtree
                                            && covers_root,
                                        scratch_alias_only: false,
                                        scratch_resolved_target: false,
                                        scratch_plain_verified: false,
                                        scratch_collapsed: false,
                                        namespace_event: false,
                                        scratch_preserve_leaf_last: None,
                                        scratch_modify_any_last: None,
                                        scratch_data_write_last: None,
                                        scratch_from_access_error: false,
                                        scratch_ancestor_retargeted: false,
                                        scratch_leaf_modify_any_retargeted: false,
                                        scratch_unresolved_retarget_seq: self
                                            .scratch_retarget_log
                                            .current_seq(),
                                        scratch_ingress_root_components: 0,
                                        scratch_failed_component_depth: 0,
                                        scratch_missing_overflow_ancestor: false,
                                        first: arrival,
                                        last: arrival,
                                        raw_kind: Some(event.kind),
                                        observation,
                                    },
                                    now,
                                );
                            }
                            WorkspaceEventClass::RootScratch(matched_root) if active_checks => {
                                let normalized = normalize_user_facing_path(path);
                                if scratch_attr_invalidation_kind {
                                    // Evict any exact plain-dir or plain-file entry at `path`
                                    // and its descendants while leaving confirmed plain parent
                                    // directories in `scratch_plain_prefixes` intact. On Windows
                                    // `notify` 8.2.0, `FILE_ACTION_MODIFIED` (`Modify(Any)`)
                                    // cannot distinguish ordinary writes from an in-place
                                    // `FSCTL_SET_REPARSE_POINT` conversion, so exact-leaf
                                    // inspection at delivery time (with zero ancestor stats) is
                                    // required for soundness across pre-drain remove/retarget;
                                    // pure `Modify(Data)` and namespace events hit the 0-syscall
                                    // fast path.
                                    self.invalidate_scratch_plain_entries(&normalized, true);
                                }
                                if namespace_event_kind || modify_any_event_kind {
                                    // Only namespace events and Windows `Modify(Any)` can
                                    // retarget a symlink/junction (ordinary `Modify(Metadata)`
                                    // such as chmod on a plain parent dir cannot).
                                    self.mark_unresolved_scratch_retargeted(
                                        &normalized,
                                        namespace_event_kind,
                                    );
                                    if self.scratch_retarget_tracking_active() {
                                        self.scratch_retarget_log.record(
                                            &normalized,
                                            namespace_event_kind,
                                            false,
                                            None,
                                        );
                                    }
                                }
                                let ingress_root_components =
                                    matched_root.components().count().min(u16::MAX as usize) as u16;
                                let scratch_fact = WorkspaceDirtyFact {
                                    kind,
                                    covers_watched_root: false,
                                    scratch_alias_only: true,
                                    scratch_resolved_target: false,
                                    scratch_plain_verified: false,
                                    scratch_collapsed: false,
                                    namespace_event: false,
                                    scratch_preserve_leaf_last: preserve_leaf_event_kind
                                        .then_some(arrival),
                                    scratch_modify_any_last: modify_any_event_kind
                                        .then_some(arrival),
                                    scratch_data_write_last: data_write_event_kind
                                        .then_some(arrival),
                                    scratch_from_access_error: false,
                                    scratch_ancestor_retargeted: false,
                                    scratch_leaf_modify_any_retargeted: false,
                                    scratch_unresolved_retarget_seq: self
                                        .scratch_retarget_log
                                        .current_seq(),
                                    scratch_ingress_root_components: ingress_root_components,
                                    scratch_failed_component_depth: 0,
                                    scratch_missing_overflow_ancestor: false,
                                    first: arrival,
                                    last: arrival,
                                    raw_kind: Some(event.kind),
                                    observation,
                                };
                                if defer_scratch {
                                    delivered_scratch.push(DeliveredScratchEvent {
                                        watched_root: matched_root,
                                        path: normalized,
                                        fact: scratch_fact,
                                    });
                                } else {
                                    self.insert_scratch(
                                        matched_root,
                                        &normalized,
                                        scratch_fact,
                                        now,
                                    );
                                }
                            }
                            WorkspaceEventClass::RootScratch(_) => {
                                let normalized = normalize_user_facing_path(path);
                                if scratch_attr_invalidation_kind {
                                    self.invalidate_scratch_plain_entries(&normalized, true);
                                }
                                if namespace_event_kind || modify_any_event_kind {
                                    self.mark_unresolved_scratch_retargeted(
                                        &normalized,
                                        namespace_event_kind,
                                    );
                                    if self.scratch_retarget_tracking_active() {
                                        self.scratch_retarget_log.record(
                                            &normalized,
                                            namespace_event_kind,
                                            false,
                                            None,
                                        );
                                    }
                                }
                            }
                            WorkspaceEventClass::Ignored => {
                                if (namespace_event_kind || modify_any_event_kind)
                                    && self.scratch_retarget_tracking_active()
                                {
                                    let normalized = normalize_user_facing_path(path);
                                    self.mark_unresolved_scratch_retargeted(
                                        &normalized,
                                        namespace_event_kind,
                                    );
                                    let promote_to_tracked = self
                                        .ignored_event_overlaps_unverified_scratch_root(
                                            &normalized,
                                        );
                                    let overflow_scope_root = if promote_to_tracked {
                                        None
                                    } else {
                                        workspace_ignored_subtree_root(
                                            &normalized,
                                            &self.watch_roots,
                                            &live_roots,
                                        )
                                    };
                                    self.scratch_retarget_log.record(
                                        &normalized,
                                        namespace_event_kind,
                                        !promote_to_tracked,
                                        overflow_scope_root.as_deref(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            _ => {
                self.clear_scratch_plain_prefixes();
                if self.scratch_retarget_tracking_active() {
                    self.scratch_retarget_log.record_overflow();
                }
                self.insert(
                    FsPath::new(""),
                    WorkspaceDirtyFact {
                        kind: WorkspaceFileChangeKind::Subtree,
                        covers_watched_root: false,
                        scratch_alias_only: false,
                        scratch_resolved_target: false,
                        scratch_plain_verified: false,
                        scratch_collapsed: false,
                        namespace_event: false,
                        scratch_preserve_leaf_last: None,
                        scratch_modify_any_last: None,
                        scratch_data_write_last: None,
                        scratch_from_access_error: false,
                        scratch_ancestor_retargeted: false,
                        scratch_leaf_modify_any_retargeted: false,
                        scratch_unresolved_retarget_seq: self.scratch_retarget_log.current_seq(),
                        scratch_ingress_root_components: 0,
                        scratch_failed_component_depth: 0,
                        scratch_missing_overflow_ancestor: false,
                        first: arrival,
                        last: arrival,
                        raw_kind: None,
                        observation,
                    },
                    now,
                );
            }
        }
        delivered_scratch
    }

    pub(crate) fn scratch_plain_prefix_contains(&self, exact_path: &FsPath) -> bool {
        let folded = engram_path_key(exact_path);
        self.scratch_plain_prefixes
            .get(&folded)
            .is_some_and(|exact| exact.contains(exact_path))
    }

    pub(crate) fn scratch_plain_file_contains(&self, exact_path: &FsPath) -> bool {
        let folded = engram_path_key(exact_path);
        self.scratch_plain_files
            .get(&folded)
            .is_some_and(|exact| exact.contains(exact_path))
    }

    pub(super) fn clear_scratch_plain_prefixes(&mut self) {
        self.scratch_plain_prefixes.clear();
        self.scratch_plain_prefix_count = 0;
        self.scratch_plain_files.clear();
        self.scratch_plain_file_count = 0;
        self.scratch_plain_prefix_generation = self.scratch_plain_prefix_generation.wrapping_add(1);
    }

    fn invalidate_folded_prefix_map(
        map: &mut BTreeMap<String, BTreeSet<PathBuf>>,
        count: &mut usize,
        folded: &str,
        include_exact: bool,
    ) -> usize {
        if map.is_empty() {
            return 0;
        }
        let mut removed_total = 0usize;
        if include_exact {
            if let Some(removed) = map.remove(folded) {
                removed_total += removed.len();
                *count = count.saturating_sub(removed.len());
            }
        }
        // Contiguous BTree range for all folded keys starting with `{folded}/`
        // (`'/'` is 0x2F, `'0'` is 0x30): O(log N + k_removed) instead of scanning
        // the entire memo on every namespace event.
        let start = format!("{folded}/");
        let end = format!("{folded}0");
        let descendants: Vec<String> = map
            .range((
                std::ops::Bound::Included(start),
                std::ops::Bound::Excluded(end),
            ))
            .map(|(key, _)| key.clone())
            .collect();
        for key in descendants {
            if let Some(removed) = map.remove(&key) {
                removed_total += removed.len();
                *count = count.saturating_sub(removed.len());
            }
        }
        removed_total
    }

    pub(super) fn invalidate_scratch_plain_entries(
        &mut self,
        path: &FsPath,
        include_exact_file: bool,
    ) {
        let normalized = normalize_user_facing_path(path);
        let exact_known_plain_file =
            !include_exact_file && self.scratch_plain_file_contains(&normalized);
        if include_exact_file || !exact_known_plain_file {
            self.scratch_plain_prefix_generation =
                self.scratch_plain_prefix_generation.wrapping_add(1);
        }
        if self.scratch_plain_prefixes.is_empty() && self.scratch_plain_files.is_empty() {
            return;
        }
        let folded = engram_path_key(&normalized);
        if folded.is_empty() || folded.len() > WORKSPACE_PENDING_PATH_BYTES {
            self.scratch_plain_prefixes.clear();
            self.scratch_plain_prefix_count = 0;
            self.scratch_plain_files.clear();
            self.scratch_plain_file_count = 0;
            self.scratch_plain_prefix_generation =
                self.scratch_plain_prefix_generation.wrapping_add(1);
            return;
        }
        let removed_dirs = Self::invalidate_folded_prefix_map(
            &mut self.scratch_plain_prefixes,
            &mut self.scratch_plain_prefix_count,
            &folded,
            true,
        );
        let removed_files = Self::invalidate_folded_prefix_map(
            &mut self.scratch_plain_files,
            &mut self.scratch_plain_file_count,
            &folded,
            include_exact_file,
        );
        if exact_known_plain_file && (removed_dirs > 0 || removed_files > 0) {
            self.scratch_plain_prefix_generation =
                self.scratch_plain_prefix_generation.wrapping_add(1);
        }
    }

    pub(super) fn record_scratch_plain_entries(
        &mut self,
        dirs: Vec<PathBuf>,
        files: Vec<PathBuf>,
        expected_generation: u64,
    ) {
        if self.scratch_plain_prefix_generation != expected_generation {
            return;
        }
        for dir in dirs {
            if self.scratch_plain_prefix_count >= WORKSPACE_PENDING_SCRATCH_PLAIN_PREFIX_CAP {
                break;
            }
            if dir.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES {
                continue;
            }
            let folded = engram_path_key(&dir);
            if folded.len() > WORKSPACE_PENDING_PATH_BYTES {
                continue;
            }
            if self
                .scratch_plain_prefixes
                .entry(folded)
                .or_default()
                .insert(dir)
            {
                self.scratch_plain_prefix_count += 1;
            }
        }
        for file in files {
            if self.scratch_plain_file_count >= WORKSPACE_PENDING_SCRATCH_PLAIN_FILES_CAP {
                break;
            }
            if file.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES {
                continue;
            }
            let folded = engram_path_key(&file);
            if folded.len() > WORKSPACE_PENDING_PATH_BYTES {
                continue;
            }
            if self
                .scratch_plain_files
                .entry(folded)
                .or_default()
                .insert(file)
            {
                self.scratch_plain_file_count += 1;
            }
        }
    }

    pub(super) fn all_watch_roots_snapshot(&self) -> Vec<PathBuf> {
        let mut roots = self.watch_roots.clone();
        if let Some(live) = &self.live_watch_roots {
            roots.extend(
                live.lock()
                    .expect("workspace live watch roots mutex poisoned")
                    .roots_vec(),
            );
        }
        roots
    }

    pub(crate) fn record_confirmed_scratch_aliases(
        &mut self,
        aliases: Vec<(PathBuf, PathBuf, WorkspaceDirtyFact)>,
        now: std::time::Instant,
    ) {
        if aliases.is_empty() {
            return;
        }
        self.oldest.get_or_insert(now);
        self.newest = Some(now);
        for (target_root, path, fact) in aliases {
            let path_oversized = path.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES;
            if !path_oversized {
                if let Some(existing) = self.scratch_confirmed_aliases.get_mut(&path) {
                    existing.merge(fact);
                    continue;
                }
            }
            if !path_oversized
                && self.scratch_confirmed_aliases.len()
                    < WORKSPACE_PENDING_SCRATCH_CONFIRMED_ALIASES_MAX
            {
                self.scratch_confirmed_aliases.insert(path, fact);
            } else {
                let mut overflow_fact = fact;
                overflow_fact.kind = WorkspaceFileChangeKind::Subtree;
                overflow_fact.covers_watched_root = true;
                overflow_fact.scratch_alias_only = true;
                overflow_fact.scratch_resolved_target = true;
                overflow_fact.scratch_collapsed = true;
                if target_root.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES {
                    self.scratch_confirmed_alias_overflow_roots
                        .entry(target_root)
                        .and_modify(|existing| existing.merge(overflow_fact))
                        .or_insert(overflow_fact);
                } else {
                    match &mut self.scratch_unresolved_overflow_summary {
                        Some(existing) => existing.merge(overflow_fact),
                        None => self.scratch_unresolved_overflow_summary = Some(overflow_fact),
                    }
                }
            }
        }
    }

    fn mark_folded_unresolved_map_retargeted(
        map: &mut BTreeMap<String, BTreeMap<PathBuf, WorkspaceDirtyFact>>,
        folded: &str,
        is_namespace_event: bool,
    ) {
        if map.is_empty() {
            return;
        }
        if folded.is_empty() {
            if is_namespace_event {
                for bucket in map.values_mut() {
                    for fact in bucket.values_mut() {
                        fact.scratch_ancestor_retargeted = true;
                    }
                }
            }
            return;
        }
        // O(log N) exact-path lookup: only data-written leaves can be retargeted
        // in place on the exact path. Namespace events (`Remove`/`Create`/`Rename`)
        // set `scratch_ancestor_retargeted` (GlobalLoss even if replaced by plain),
        // while `Modify(Any)` sets `scratch_leaf_modify_any_retargeted` (GlobalLoss
        // if drain sees a `ConfirmedLink`, still dropping plain/NotFound leaves).
        if let Some(bucket) = map.get_mut(folded) {
            for fact in bucket.values_mut() {
                if fact.scratch_data_write_last.is_some() || fact.scratch_modify_any_last.is_some()
                {
                    if is_namespace_event {
                        fact.scratch_ancestor_retargeted = true;
                    } else {
                        fact.scratch_leaf_modify_any_retargeted = true;
                    }
                }
            }
        }
        // O(log N + k_descendants) contiguous BTree range for strict descendants
        // starting with `{folded}/` (`'/'` is 0x2F, `'0'` is 0x30): only real
        // namespace events (`Create`/`Remove`/`Modify(Name)`/`Any`/`Other`) set
        // `scratch_ancestor_retargeted` on descendants. Windows parent-directory
        // `Modify(Any)` is recorded in `scratch_retarget_log.modify_any_paths`
        // and checked ONLY on confirmed symlink/reparse hops at drain so plain
        // parent-directory `Modify(Any)` noise never falsely fences a cleared
        // transient access-error leaf.
        if is_namespace_event {
            let start = format!("{folded}/");
            let end = format!("{folded}0");
            for (_, bucket) in map.range_mut((
                std::ops::Bound::Included(start),
                std::ops::Bound::Excluded(end),
            )) {
                for fact in bucket.values_mut() {
                    fact.scratch_ancestor_retargeted = true;
                }
            }
        }
    }

    pub(super) fn mark_unresolved_scratch_retargeted(
        &mut self,
        normalized: &FsPath,
        is_namespace_event: bool,
    ) {
        if self.scratch_unresolved_paths.is_empty() && self.scratch_unresolved_missing.is_empty() {
            return;
        }
        let folded = engram_path_key(normalized);
        Self::mark_folded_unresolved_map_retargeted(
            &mut self.scratch_unresolved_paths,
            &folded,
            is_namespace_event,
        );
        Self::mark_folded_unresolved_map_retargeted(
            &mut self.scratch_unresolved_missing,
            &folded,
            is_namespace_event,
        );
    }

    pub(crate) fn record_missing_intermediate_scratch_paths(
        &mut self,
        missing: Vec<(PathBuf, PathBuf, WorkspaceDirtyFact)>,
        now: std::time::Instant,
    ) {
        if missing.is_empty() {
            return;
        }
        self.oldest.get_or_insert(now);
        self.newest = Some(now);
        for (missing_component, path, mut fact) in missing {
            fact.scratch_plain_verified = false;
            fact.scratch_resolved_target = false;
            fact.scratch_missing_overflow_ancestor = false;
            if let Some(root) = scratch_root_from_path(&path, fact.scratch_ingress_root_components)
            {
                self.record_queued_unverified_root(&root);
            }
            let path_oversized = path.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES;
            let folded = if path_oversized {
                String::new()
            } else {
                engram_path_key(&path)
            };
            let exact_oversized = path_oversized || folded.len() > WORKSPACE_PENDING_PATH_BYTES;
            if !exact_oversized {
                if let Some(existing) = self
                    .scratch_unresolved_missing
                    .get_mut(&folded)
                    .and_then(|bucket| bucket.get_mut(&path))
                {
                    existing.merge(fact);
                    continue;
                }
            }
            if !exact_oversized
                && self.scratch_unresolved_missing_count < WORKSPACE_PENDING_SCRATCH_MISSING_MAX
            {
                self.scratch_unresolved_missing
                    .entry(folded)
                    .or_default()
                    .insert(path, fact);
                self.scratch_unresolved_missing_count += 1;
            } else {
                // Past 1,024 exact missing paths (or for paths > 16 KiB), track
                // bounded unique first-missing ancestors (up to 1,024). On
                // collapse, drain checks each ancestor once: if it is STILL
                // `NotFound` (ordinary vanished `.tmp/` fixture churn), it stays
                // unfenced; if it NOW EXISTS (reappeared link or recreated dir)
                // or errors, drain emits global observation loss.
                let mut ancestor_fact = fact;
                ancestor_fact.kind = WorkspaceFileChangeKind::Subtree;
                ancestor_fact.scratch_missing_overflow_ancestor = true;
                let ancestor_oversized =
                    missing_component.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES;
                if !ancestor_oversized {
                    if let Some(existing) = self
                        .scratch_missing_overflow_ancestors
                        .get_mut(&missing_component)
                    {
                        existing.merge(ancestor_fact);
                        continue;
                    }
                }
                if !ancestor_oversized
                    && self.scratch_missing_overflow_ancestors.len()
                        < WORKSPACE_PENDING_SCRATCH_MISSING_ANCESTORS_MAX
                {
                    self.scratch_missing_overflow_ancestors
                        .insert(missing_component, ancestor_fact);
                } else {
                    let mut overflow_fact = fact;
                    overflow_fact.kind = WorkspaceFileChangeKind::Subtree;
                    overflow_fact.covers_watched_root = true;
                    overflow_fact.scratch_alias_only = true;
                    overflow_fact.scratch_resolved_target = true;
                    overflow_fact.scratch_collapsed = true;
                    overflow_fact.scratch_missing_overflow_ancestor = false;
                    match &mut self.scratch_missing_overflow_summary {
                        Some(existing) => existing.merge(overflow_fact),
                        None => self.scratch_missing_overflow_summary = Some(overflow_fact),
                    }
                }
            }
        }
    }

    pub(crate) fn record_unresolved_scratch_paths(
        &mut self,
        unresolved: Vec<(PathBuf, WorkspaceDirtyFact)>,
        now: std::time::Instant,
    ) {
        if unresolved.is_empty() {
            return;
        }
        self.oldest.get_or_insert(now);
        self.newest = Some(now);
        for (path, mut fact) in unresolved {
            fact.scratch_plain_verified = false;
            fact.scratch_resolved_target = false;
            fact.scratch_from_access_error = true;
            fact.scratch_missing_overflow_ancestor = false;
            if let Some(root) = scratch_root_from_path(&path, fact.scratch_ingress_root_components)
            {
                self.record_queued_unverified_root(&root);
            }
            let path_oversized = path.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES;
            let folded = if path_oversized {
                String::new()
            } else {
                engram_path_key(&path)
            };
            let exact_oversized = path_oversized || folded.len() > WORKSPACE_PENDING_PATH_BYTES;
            if !exact_oversized {
                if let Some(existing) = self
                    .scratch_unresolved_paths
                    .get_mut(&folded)
                    .and_then(|bucket| bucket.get_mut(&path))
                {
                    existing.merge(fact);
                    continue;
                }
            }
            if !exact_oversized
                && self.scratch_unresolved_path_count < WORKSPACE_PENDING_SCRATCH_UNRESOLVED_MAX
            {
                self.scratch_unresolved_paths
                    .entry(folded)
                    .or_default()
                    .insert(path, fact);
                self.scratch_unresolved_path_count += 1;
            } else {
                // True bounded-memory overflow of unresolved scratch paths (or
                // paths > 16 KiB) whose target root is unknown (an unresolved
                // alias under `A/.tmp` may target separately watched `B`):
                // record global observation loss rather than pinning lexical
                // `watched_root` as a resolved target.
                let mut overflow_fact = fact;
                overflow_fact.kind = WorkspaceFileChangeKind::Subtree;
                overflow_fact.covers_watched_root = true;
                overflow_fact.scratch_alias_only = true;
                overflow_fact.scratch_resolved_target = true;
                overflow_fact.scratch_collapsed = true;
                match &mut self.scratch_unresolved_overflow_summary {
                    Some(existing) => existing.merge(overflow_fact),
                    None => self.scratch_unresolved_overflow_summary = Some(overflow_fact),
                }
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

    pub(super) fn insert_scratch(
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
        if !fact.scratch_plain_verified {
            let seq = fact.scratch_unresolved_retarget_seq;
            self.scratch_unverified_trie_min_seq = Some(
                self.scratch_unverified_trie_min_seq
                    .map_or(seq, |cur| cur.min(seq)),
            );
            self.record_queued_unverified_root(&watched_root);
        }
        let initial_prefix = Self::scratch_prefix_bytes(&watched_root);
        if watched_root.join(".tmp").as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES
            || initial_prefix > WORKSPACE_PENDING_PATH_BYTES
        {
            self.record_global_scratch_overflow(fact.first);
            return;
        }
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

    #[allow(clippy::too_many_arguments)]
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

    fn scratch_early_drain_pressure(&self) -> bool {
        self.scratch_collapsed_any
            || !self.scratch_confirmed_alias_overflow_roots.is_empty()
            || self.scratch_unresolved_overflow_summary.is_some()
            || self.scratch_unresolved_path_count
                >= WORKSPACE_PENDING_SCRATCH_UNRESOLVED_EARLY_DRAIN
            || self.scratch_unresolved_missing_count
                >= WORKSPACE_PENDING_SCRATCH_MISSING_EARLY_DRAIN
            || self.scratch_roots.len() >= WORKSPACE_PENDING_SCRATCH_ROOTS_EARLY_DRAIN
            || self.scratch_total_nodes >= WORKSPACE_PENDING_SCRATCH_EARLY_DRAIN_NODES
    }

    fn scratch_early_drain_due(&self, now: std::time::Instant) -> bool {
        self.scratch_early_drain_pressure()
            && self.last_scratch_early_drain.is_none_or(|at| {
                now.saturating_duration_since(at) >= WORKSPACE_PENDING_SCRATCH_EARLY_DRAIN_COOLDOWN
            })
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
        self.scratch_early_drain_due(now)
            || self
                .oldest
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
            || self
                .newest
                .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(250))
    }

    #[cfg(test)]
    pub(crate) fn take(&mut self) -> Vec<(PathBuf, WorkspaceDirtyFact)> {
        self.take_at(std::time::Instant::now())
    }

    #[cfg(test)]
    pub(crate) fn take_at(
        &mut self,
        now: std::time::Instant,
    ) -> Vec<(PathBuf, WorkspaceDirtyFact)> {
        self.take_at_internal(now, false).0
    }

    pub(crate) fn take_at_for_drain(
        &mut self,
        now: std::time::Instant,
    ) -> (Vec<(PathBuf, WorkspaceDirtyFact)>, Option<u64>) {
        self.take_at_internal(now, true)
    }

    fn take_at_internal(
        &mut self,
        now: std::time::Instant,
        track_in_flight: bool,
    ) -> (Vec<(PathBuf, WorkspaceDirtyFact)>, Option<u64>) {
        if self.scratch_early_drain_pressure() {
            self.last_scratch_early_drain = Some(now);
        }
        self.oldest = None;
        self.newest = None;
        self.scratch_total_nodes = 0;
        self.scratch_total_bytes = 0;
        self.scratch_unverified_trie_min_seq = None;
        let queued_unverified_roots = std::mem::take(&mut self.scratch_queued_unverified_roots);
        let queued_unverified_roots_overflow =
            std::mem::take(&mut self.scratch_queued_unverified_roots_overflow);
        let had_scratch_collapse = self.scratch_collapsed_any;
        self.scratch_collapsed_any = false;
        self.clear_scratch_plain_prefixes();
        let current_retarget_seq = self.scratch_retarget_log.current_seq();
        let unresolved_paths = std::mem::take(&mut self.scratch_unresolved_paths);
        self.scratch_unresolved_path_count = 0;
        let unresolved_missing = std::mem::take(&mut self.scratch_unresolved_missing);
        self.scratch_unresolved_missing_count = 0;
        let missing_overflow_ancestors =
            std::mem::take(&mut self.scratch_missing_overflow_ancestors);
        let missing_overflow = self.scratch_missing_overflow_summary.take();
        let unresolved_overflow = self.scratch_unresolved_overflow_summary.take();
        let overflow = self.scratch_overflow_summary.take();
        let mut out = Vec::new();
        std::mem::take(&mut self.root).drain(&mut PathBuf::new(), &mut out);
        for (watched_root, node) in std::mem::take(&mut self.scratch_roots) {
            let mut scratch_base = watched_root.join(".tmp");
            node.drain(&mut scratch_base, &mut out);
        }
        for (path, fact) in std::mem::take(&mut self.scratch_confirmed_aliases) {
            out.push((path, fact));
        }
        for bucket in unresolved_paths.into_values() {
            for (path, fact) in bucket {
                out.push((path, fact));
            }
        }
        if had_scratch_collapse {
            for bucket in unresolved_missing.into_values() {
                for (path, fact) in bucket {
                    out.push((path, fact));
                }
            }
            for (ancestor, fact) in missing_overflow_ancestors {
                out.push((ancestor, fact));
            }
            if let Some(missing_overflow) = missing_overflow {
                out.push((PathBuf::new(), missing_overflow));
            }
        } else {
            let mut missing_flags = HashMap::<PathBuf, (bool, bool, u64)>::new();
            for bucket in unresolved_missing.into_values() {
                for (path, fact) in bucket {
                    missing_flags.insert(
                        path,
                        (
                            fact.scratch_ancestor_retargeted,
                            fact.scratch_leaf_modify_any_retargeted,
                            fact.scratch_unresolved_retarget_seq,
                        ),
                    );
                }
            }
            if !missing_flags.is_empty() {
                for (path, fact) in &mut out {
                    if fact.scratch_alias_only
                        && !fact.scratch_resolved_target
                        && !fact.scratch_plain_verified
                    {
                        if let Some(&(anc, leaf_any, retarget_seq)) = missing_flags.get(path) {
                            fact.scratch_ancestor_retargeted |= anc;
                            fact.scratch_leaf_modify_any_retargeted |= leaf_any;
                            fact.scratch_unresolved_retarget_seq =
                                fact.scratch_unresolved_retarget_seq.min(retarget_seq);
                        }
                    }
                }
            }
        }
        for (watched_root, fact) in std::mem::take(&mut self.scratch_confirmed_alias_overflow_roots)
        {
            out.push((watched_root, fact));
        }
        if let Some(unresolved_overflow) = unresolved_overflow {
            out.push((PathBuf::new(), unresolved_overflow));
        }
        if let Some(overflow) = overflow {
            out.push((
                PathBuf::new(),
                WorkspaceDirtyFact {
                    kind: WorkspaceFileChangeKind::Subtree,
                    covers_watched_root: false,
                    scratch_alias_only: true,
                    scratch_resolved_target: false,
                    scratch_plain_verified: false,
                    scratch_collapsed: true,
                    namespace_event: false,
                    scratch_preserve_leaf_last: None,
                    scratch_modify_any_last: None,
                    scratch_data_write_last: None,
                    scratch_from_access_error: false,
                    scratch_ancestor_retargeted: false,
                    scratch_leaf_modify_any_retargeted: false,
                    scratch_unresolved_retarget_seq: current_retarget_seq,
                    scratch_ingress_root_components: 0,
                    scratch_failed_component_depth: 0,
                    scratch_missing_overflow_ancestor: false,
                    first: overflow.first,
                    last: overflow.last,
                    raw_kind: None,
                    observation: None,
                },
            ));
        }
        let batch_min_unverified_seq = out
            .iter()
            .filter(|(_, fact)| {
                fact.scratch_alias_only
                    && !fact.covers_watched_root
                    && !fact.scratch_resolved_target
                    && !fact.scratch_plain_verified
                    && !fact.scratch_missing_overflow_ancestor
            })
            .map(|(_, fact)| fact.scratch_unresolved_retarget_seq)
            .min();
        let drain_id = if track_in_flight {
            if let Some(min_seq) = batch_min_unverified_seq {
                self.scratch_next_drain_id = self.scratch_next_drain_id.wrapping_add(1);
                let id = self.scratch_next_drain_id;
                self.scratch_in_flight_drains.insert(
                    id,
                    (
                        min_seq,
                        queued_unverified_roots.into_iter().collect(),
                        queued_unverified_roots_overflow,
                    ),
                );
                Some(id)
            } else {
                None
            }
        } else {
            None
        };
        self.prune_retarget_log_if_needed();
        (out, drain_id)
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
            scratch_resolved_target: false,
            scratch_plain_verified: false,
            scratch_collapsed: false,
            namespace_event: false,
            scratch_preserve_leaf_last: None,
            scratch_modify_any_last: None,
            scratch_data_write_last: None,
            scratch_from_access_error: false,
            scratch_ancestor_retargeted: false,
            scratch_leaf_modify_any_retargeted: false,
            scratch_unresolved_retarget_seq: 0,
            scratch_ingress_root_components: 0,
            scratch_failed_component_depth: 0,
            scratch_missing_overflow_ancestor: false,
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

    #[test]
    fn scratch_pending_maps_enforce_byte_cap_on_long_roots_folded_keys_and_scope_roots() {
        let now = std::time::Instant::now();
        let base_root = std::env::current_dir().unwrap();

        // 1. Oversized `watched_root` in `insert_scratch` must route to global
        // scratch overflow instead of inserting an oversized root key.
        let mut pending = WorkspacePendingChanges::default();
        let huge_root = base_root.join("r".repeat(WORKSPACE_PENDING_PATH_BYTES + 128));
        let huge_path = huge_root.join(".tmp").join("file.txt");
        let mut scratch_fact = fact(1);
        scratch_fact.scratch_alias_only = true;
        pending.insert_scratch(huge_root.clone(), &huge_path, scratch_fact, now);
        assert!(
            pending.scratch_roots.is_empty(),
            "oversized watched_root must never be inserted into scratch_roots"
        );
        let batch = pending.take();
        assert!(!batch.is_empty());
        assert!(
            batch
                .iter()
                .all(|(p, _)| p.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES),
            "drained global overflow for oversized watched_root must emit bounded path"
        );

        // 2. Unicode lowercasing expansion (`İ` U+0130: 2 UTF-8 bytes -> `i\u{307}`:
        // 3 UTF-8 bytes) on case-folding platforms (Windows/macOS) can push a
        // native path <= 16 KiB over 16 KiB when folded: `record_scratch_plain_entries`
        // must skip both dir and file entries whose stored folded key exceeds 16 KiB.
        #[cfg(any(windows, target_os = "macos"))]
        {
            let expanded_segment = "\u{0130}".repeat(6_000); // 12,000 bytes native -> 18,000 bytes folded
            let expanded_dir = base_root.join(".tmp").join(&expanded_segment);
            let expanded_file = base_root
                .join(".tmp")
                .join(format!("{expanded_segment}.txt"));
            assert!(expanded_dir.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES);
            assert!(engram_path_key(&expanded_dir).len() > WORKSPACE_PENDING_PATH_BYTES);
            assert!(expanded_file.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES);
            assert!(engram_path_key(&expanded_file).len() > WORKSPACE_PENDING_PATH_BYTES);
            let mut plain_pending = WorkspacePendingChanges::default();
            let plain_gen = plain_pending.scratch_plain_prefix_generation;
            plain_pending.record_scratch_plain_entries(
                vec![expanded_dir],
                vec![expanded_file],
                plain_gen,
            );
            assert!(
                plain_pending.scratch_plain_prefixes.is_empty(),
                "plain prefix cache must skip entries whose folded key exceeds 16 KiB"
            );
            assert!(
                plain_pending.scratch_plain_files.is_empty(),
                "plain file cache must skip entries whose folded key exceeds 16 KiB"
            );
        }
        // Cross-platform native >16 KiB guard in `record_scratch_plain_entries`.
        {
            let oversized_plain_dir = base_root
                .join(".tmp")
                .join("p".repeat(WORKSPACE_PENDING_PATH_BYTES + 128));
            let oversized_plain_file = base_root.join(".tmp").join(format!(
                "{}.txt",
                "f".repeat(WORKSPACE_PENDING_PATH_BYTES + 128)
            ));
            let mut plain_pending = WorkspacePendingChanges::default();
            let plain_gen = plain_pending.scratch_plain_prefix_generation;
            plain_pending.record_scratch_plain_entries(
                vec![oversized_plain_dir],
                vec![oversized_plain_file],
                plain_gen,
            );
            assert!(plain_pending.scratch_plain_prefixes.is_empty());
            assert!(plain_pending.scratch_plain_files.is_empty());
        }

        // 3. Oversized `overflow_scope_root` in `ScratchRetargetBucket::record`
        // must escalate to global overflow instead of retaining an oversized
        // `scope_key` in `namespace_overflow_roots`.
        let mut log = WorkspaceScratchRetargetLog::default();
        let before_seq = log.current_seq();
        let oversized_scope = base_root.join("s".repeat(WORKSPACE_PENDING_PATH_BYTES + 128));
        log.record(
            &oversized_scope.join("child"),
            true,
            true,
            Some(&oversized_scope),
        );
        assert!(
            log.ignored.namespace_overflow_roots.is_empty(),
            "oversized overflow_scope_root must never be stored in namespace_overflow_roots"
        );
        assert!(
            log.has_namespace_since(&base_root.join("unrelated"), before_seq),
            "oversized overflow_scope_root must escalate to global ignored overflow"
        );
    }
}
