// Windows ReadDirectoryChangesW cannot prune descendants of a recursive
// subscription. Keep directory names on a shallow watch, then attach one
// recursive watch per ordinary child. The watch thread owns both sets.
use super::{
    Directories, RETRY, Registration, directory_identity, open_directory, registration_changed,
};
use crate::api::{WorkspaceFileChangeEvent, WorkspaceFileChangeKind};
use crate::state::AppState;
use crate::workspace_watch::{
    WATCH_BACKSTOP, WorkspacePendingChanges, WorkspaceWatchSnapshot, workspace_ignore_rule,
    workspace_path_is_link_or_reparse,
};
use notify::RecursiveMode;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

#[cfg(test)]
mod tests;

// Split at every selected root. Between overlapping selections we also
// need shallow watches down the connecting branch, or an outer recursive
// watch would deliver the inner root's excluded traffic a second way.
// Stop at exclusions: the selected descendant watches itself independently.
pub(super) fn anchors(roots: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    let mut anchors = roots.clone();
    for root in roots {
        let Some(outer) = root.ancestors().skip(1).find(|p| roots.contains(*p)) else {
            continue;
        };
        let mut path = outer.to_owned();
        for part in root.strip_prefix(outer).unwrap().components() {
            path.push(part);
            if path == *root || workspace_ignore_rule(&path, outer).is_some() {
                break;
            }
            anchors.insert(path.clone());
        }
    }
    anchors
}

#[derive(Default)]
struct Branch {
    selected: bool,
    installed: Directories,
    // A failed child gets one short retry. A full scan that finds the
    // same failure again must not start another short retry cycle.
    failed: BTreeSet<PathBuf>,
}

#[derive(Default)]
pub(in crate::workspace_watch) struct SplitWatches {
    branches: BTreeMap<PathBuf, Branch>,
    retry: BTreeSet<PathBuf>,
    retry_children: BTreeSet<PathBuf>,
    next_retry: Option<Instant>,
    backstop: Option<Instant>,
}

type Apply<'a> = dyn FnMut(&Path, Option<RecursiveMode>) -> bool + 'a;

// notify may have opened a file or followed a junction that replaced the
// directory during installation. Do not keep such a registration.
fn attach(path: &Path, mode: RecursiveMode, apply: &mut Apply<'_>) -> bool {
    if !apply(path, Some(mode)) {
        return false;
    }
    if super::nested_root_changed(path) {
        apply(path, None);
        return false;
    }
    true
}

impl SplitWatches {
    pub(in crate::workspace_watch) fn sync(
        &mut self,
        snapshot: &mut WorkspaceWatchSnapshot,
        pending: &Mutex<WorkspacePendingChanges>,
        now: Instant,
        refreshed: bool,
        state: &AppState,
        apply: &mut Apply<'_>,
    ) {
        let hints = std::mem::take(
            &mut pending
                .lock()
                .expect("workspace pending mutex poisoned")
                .namespace,
        );
        let retry = self.next_retry.is_some_and(|due| now >= due);
        let backstop = self.backstop.is_none_or(|due| now >= due);
        if !refreshed
            && !retry
            && !backstop
            && !hints.reset
            && !hints.rescan
            && hints.children.is_empty()
        {
            return;
        }

        let mut dirty = BTreeSet::new();
        let mut named = BTreeSet::new();
        let mut gaps = BTreeSet::new();
        let plan = &mut snapshot.plan;
        if retry {
            dirty.append(&mut self.retry);
            named.append(&mut self.retry_children);
            self.next_retry = None;
        }
        if backstop {
            // Recover missed namespace notifications even when unrelated
            // session arrivals keep refreshing the logical cut.
            self.backstop = Some(now + WATCH_BACKSTOP);
            dirty.extend(self.branches.keys().cloned());
        }
        if hints.reset {
            // Backend failure or lost namespace hints can hide a same-ID
            // move. Without a trustworthy path we must recover all watches.
            plan.lost_roots.extend(plan.installed.keys().cloned());
        } else if hints.rescan {
            dirty.extend(self.branches.keys().cloned());
        }
        for child in &hints.children {
            named.insert(child.clone());
            // Even a same-ID move away and back can cancel a watch.
            plan.lost_roots.extend(
                plan.installed
                    .range::<PathBuf, _>(child..)
                    .take_while(|(p, _)| p.starts_with(child))
                    .map(|(p, _)| p.clone()),
            );
        }

        if refreshed || retry || !plan.lost_roots.is_empty() {
            let missing = plan.reconcile(|root, action| {
                if action == Registration::Remove {
                    if let Some(branch) = self.branches.remove(root) {
                        for path in branch.installed.keys() {
                            apply(path, None);
                        }
                    }
                    self.retry.remove(root);
                    apply(root, None);
                    gaps.insert(root.to_owned());
                    if let Some(parent) = root.parent() {
                        dirty.insert(parent.to_owned());
                    }
                    return true;
                }
                // Promotion from a recursive child to a shallow anchor.
                // notify keys registrations by name, regardless of mode.
                if let Some(parent) = root.parent().and_then(|p| self.branches.get_mut(p))
                    && parent.installed.remove(root).is_some()
                {
                    apply(root, None);
                    gaps.insert(root.to_owned());
                }
                if !attach(root, RecursiveMode::NonRecursive, apply) {
                    return false;
                }
                self.branches.insert(root.to_owned(), Branch::default());
                dirty.insert(root.to_owned());
                gaps.insert(root.to_owned());
                true
            });
            if missing {
                self.next_retry.get_or_insert(now + RETRY);
            }
            for (path, branch) in &self.branches {
                if branch.selected != snapshot.roots.contains(path) {
                    dirty.insert(path.clone());
                }
            }
        }

        // A Windows Create(Any) often names a regular file. Only inspect
        // that name, unless a full pass already covers its parent.
        for child in named {
            let Some(root) = child.parent() else { continue };
            if dirty.contains(root) {
                continue;
            }
            let Some(branch) = self.branches.get_mut(root) else {
                continue;
            };
            if !hints.children.contains(&child) && branch.installed.contains_key(&child) {
                // A full pass already recovered this queued retry.
                continue;
            }
            let owner = root
                .ancestors()
                .find(|p| snapshot.roots.contains(*p))
                .unwrap();
            if branch.recheck(&child, owner, &plan.desired, &mut gaps, apply) {
                branch.failed.remove(&child);
                self.retry_children.remove(&child);
            } else {
                branch.failed.insert(child.clone());
                if hints.children.contains(&child) {
                    self.retry_children.insert(child);
                }
            }
        }

        for root in dirty {
            let Some(branch) = self.branches.get_mut(&root) else {
                continue;
            };
            branch.selected = snapshot.roots.contains(&root);
            let owner = root
                .ancestors()
                .find(|p| snapshot.roots.contains(*p))
                .unwrap();
            let (complete, failed) = branch.sync(
                &root,
                owner,
                &plan.desired,
                &hints.children,
                &mut gaps,
                apply,
            );
            for path in &failed {
                if !branch.failed.contains(path) || hints.children.contains(path) {
                    self.retry_children.insert(path.clone());
                }
            }
            if complete {
                branch.failed = failed;
                self.retry.remove(&root);
            } else {
                branch.failed.extend(failed);
                self.retry.insert(root);
            }
        }
        if !self.retry.is_empty() || !self.retry_children.is_empty() {
            self.next_retry.get_or_insert(now + RETRY);
        }

        // Changes between discovery and acknowledgement are unknown. Cover
        // them after attaching, even for a lost root now hidden under .tmp.
        // This is a UI refresh, never evidence of a write by an active turn.
        state.publish_workspace_files_changed(
            gaps.iter()
                .filter(|p| !p.ancestors().skip(1).any(|a| gaps.contains(a)))
                .map(|path| WorkspaceFileChangeEvent {
                    path: path.to_string_lossy().into_owned(),
                    kind: WorkspaceFileChangeKind::Subtree,
                    root_path: None,
                    session_id: None,
                    mtime_ms: None,
                    size_bytes: None,
                })
                .collect(),
        );
    }
}

impl Branch {
    // Resolve the final state after both halves of a rename or coalesced
    // create/remove events. A same-ID move may also have killed the watch.
    fn recheck(
        &mut self,
        child: &Path,
        owner: &Path,
        anchors: &Directories,
        gaps: &mut BTreeSet<PathBuf>,
        apply: &mut Apply<'_>,
    ) -> bool {
        if self.installed.remove(child).is_some() {
            apply(child, None);
            gaps.insert(child.to_owned());
        }
        if anchors.contains_key(child) || workspace_ignore_rule(child, owner).is_some() {
            return true;
        }
        match child.symlink_metadata() {
            Ok(meta) if meta.is_dir() && !workspace_path_is_link_or_reparse(child, &meta) => {
                let id = open_directory(child).as_ref().and_then(directory_identity);
                self.install(child, id, gaps, apply)
            }
            Ok(_) => true,
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        }
    }

    fn install(
        &mut self,
        path: &Path,
        id: Option<super::Identity>,
        gaps: &mut BTreeSet<PathBuf>,
        apply: &mut Apply<'_>,
    ) -> bool {
        if !attach(path, RecursiveMode::Recursive, apply) {
            return false;
        }
        gaps.insert(path.to_owned());
        self.installed.insert(path.to_owned(), id);
        true
    }

    // The shallow watch is already armed before enumeration. A concurrent
    // change queues another pass. Only an incomplete listing warrants
    // repeating the enumeration on the short retry tick.
    fn sync(
        &mut self,
        root: &Path,
        owner: &Path,
        anchors: &Directories,
        touched: &BTreeSet<PathBuf>,
        gaps: &mut BTreeSet<PathBuf>,
        apply: &mut Apply<'_>,
    ) -> (bool, BTreeSet<PathBuf>) {
        // A connector can become a selected root. Its scratch children are
        // then excluded even if this listing fails or returns only part.
        let eligible = |path: &Path| {
            !anchors.contains_key(path) && workspace_ignore_rule(path, owner).is_none()
        };
        self.installed.retain(|path, _| {
            if eligible(path) {
                return true;
            }
            apply(path, None);
            gaps.insert(path.clone());
            false
        });

        let mut failed = BTreeSet::new();
        let Ok(entries) = std::fs::read_dir(root) else {
            return (false, failed);
        };
        let mut desired = Directories::new();
        let mut complete = true;
        for entry in entries {
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let path = entry.path();
            if !eligible(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                if let Some(id) = self.installed.get(&path)
                    && !touched.contains(&path)
                    && !registration_changed(&path, *id)
                {
                    desired.insert(path, *id);
                } else {
                    failed.insert(path);
                }
                continue;
            };
            if meta.is_dir() && !workspace_path_is_link_or_reparse(&path, &meta) {
                let id = open_directory(&path).as_ref().and_then(directory_identity);
                desired.insert(path, id);
            }
        }
        self.installed.retain(|path, id| {
            if !touched.contains(path)
                && (desired.get(path) == Some(id)
                    || (!complete
                        && !desired.contains_key(path)
                        && !registration_changed(path, *id)))
            {
                return true;
            }
            apply(path, None);
            gaps.insert(path.clone());
            false
        });
        for (path, id) in desired {
            if self.installed.contains_key(&path) {
                continue;
            }
            if !self.install(&path, id, gaps, apply) {
                failed.insert(path);
            }
        }
        (complete, failed)
    }
}
