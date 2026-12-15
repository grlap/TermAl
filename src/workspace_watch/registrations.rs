// A recursive watch can be cancelled by the OS when its directory goes
// away, without notifying us. Probe physical top-level directories and
// missing workdirs with no covering registration on the short retry tick.
// A redirected workdir can switch targets while the old watch stays healthy.
use super::{
    Redirects, WatchRequests, WorkspaceDirtyFact, canonical_workspace_file_watch_root,
    pending::{ResolutionHint, resolution_key},
    workspace_ignore_rule, workspace_path_is_link_or_reparse,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod split;
#[cfg(all(windows, not(test)))]
pub(super) use split::SplitWatches;

pub(super) const RETRY: Duration = Duration::from_secs(2);

// Include the volume so replacing a mount cannot reuse a local inode.
// Probe the entry at the registered name. Following a replacement link
// could return the old ID after a move and leave notify's prefix stale.
// Failure to inspect an ID does not prohibit an otherwise valid watch.
type Identity = (u64, u128);

#[cfg(windows)]
fn open_directory(path: &Path) -> Option<std::fs::File> {
    #[cfg(test)]
    TEST_DIRECTORY_OPENS.set(TEST_DIRECTORY_OPENS.get() + 1);
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()
}

#[cfg(windows)]
fn directory_identity(handle: &std::fs::File) -> Option<Identity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ID_INFO, FileIdInfo,
        GetFileInformationByHandle, GetFileInformationByHandleEx,
    };
    // ReFS can distinguish directories with identical low 64 bits.
    let mut full = FILE_ID_INFO::default();
    // SAFETY: the handle and the correctly sized output live through the call.
    let read = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileIdInfo,
            (&mut full as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&full) as u32,
        )
    };
    if read != 0 && full.FileId.Identifier != [0; 16] {
        return Some((
            full.VolumeSerialNumber,
            u128::from_le_bytes(full.FileId.Identifier),
        ));
    }
    // Older filesystems may only support the legacy query.
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the directory handle and output structure live through the call.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return None;
    }
    Some((
        u64::from(info.dwVolumeSerialNumber),
        (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow),
    ))
}

// OPEN_REPARSE_POINT only protects the final component. A junction
// higher up can move the backend's event prefix without changing the ID.
// Query the same handle used for the ID, only on a due physical probe.
#[cfg(windows)]
fn prefix_changed(path: &Path, handle: &std::fs::File) -> bool {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    // The encoded byte count bounds the UTF-16 unit count. Allow room
    // for the verbatim UNC prefix and terminator. A longer path differs.
    let mut name = vec![0u16; path.as_os_str().len() + 9];
    // SAFETY: the handle and the writable buffer live through the call.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            handle.as_raw_handle(),
            name.as_mut_ptr(),
            name.len() as u32,
            0,
        )
    } as usize;
    if len == 0 {
        // A transient name lookup failure alone does not imply a lost watch.
        return false;
    }
    if len >= name.len() {
        return true;
    }
    let resolved = PathBuf::from(std::ffi::OsString::from_wide(&name[..len]));
    crate::paths::normalize_user_facing_path(&resolved) != path
}

#[cfg(target_os = "macos")]
fn is_public_alias(path: &Path) -> bool {
    matches!(path.to_str(), Some("/tmp" | "/var" | "/etc"))
}

#[cfg(not(windows))]
fn open_directory(path: &Path) -> Option<std::fs::Metadata> {
    // Scope collection restores these public names after canonicalization.
    // Only follow a leaf alias while its target still normalizes to this name.
    #[cfg(target_os = "macos")]
    if is_public_alias(path) {
        let target = std::fs::canonicalize(path).ok()?;
        if crate::paths::normalize_user_facing_path(&target) != path {
            return None;
        }
        return target.symlink_metadata().ok().filter(|stat| stat.is_dir());
    }
    path.symlink_metadata().ok().filter(|stat| stat.is_dir())
}

#[cfg(unix)]
fn directory_identity(stat: &std::fs::Metadata) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    Some((stat.dev(), u128::from(stat.ino())))
}

#[cfg(not(any(windows, unix)))]
fn directory_identity(_: &std::fs::Metadata) -> Option<Identity> {
    Some((0, 0))
}

#[cfg(not(windows))]
fn prefix_changed(path: &Path, _: &std::fs::Metadata) -> bool {
    // Canonical registrations have no symlink ancestors except for
    // public macOS aliases restored by normalize_user_facing_path.
    path.ancestors().skip(1).any(|parent| {
        #[cfg(target_os = "macos")]
        if is_public_alias(parent) {
            return false;
        }
        parent.is_symlink()
    })
}

#[cfg(test)]
thread_local! {
    static TEST_PHYSICAL_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(windows)]
    static TEST_DIRECTORY_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn registration_changed(path: &Path, expected: Option<Identity>) -> bool {
    #[cfg(test)]
    TEST_PHYSICAL_PROBES.set(TEST_PHYSICAL_PROBES.get() + 1);
    let directory = open_directory(path);
    directory.as_ref().and_then(directory_identity) != expected
        || directory
            .as_ref()
            .is_some_and(|dir| prefix_changed(path, dir))
        || (expected.is_none()
            && !path
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && !workspace_path_is_link_or_reparse(path, &meta)))
}

type Directories = BTreeMap<PathBuf, Option<Identity>>;

// Check directory type and physical prefix independently of identity.
// Used for pruned roots and to validate new Windows registrations.
fn nested_root_changed(path: &Path) -> bool {
    let Some(directory) = open_directory(path) else {
        return true;
    };
    // Unix open_directory already rejects non-directories and leaf links.
    // A Windows no-follow handle can refer to the replacement junction.
    #[cfg(windows)]
    if !directory
        .metadata()
        .is_ok_and(|meta| meta.is_dir() && !workspace_path_is_link_or_reparse(path, &meta))
    {
        return true;
    }
    prefix_changed(path, &directory)
}

// Metadata can be available even when the canonical path is inaccessible.
// Only promote a hint when the same lookup used by scope collection succeeds.
fn now_resolves(path: &Path) -> bool {
    path.is_dir()
        && path
            .to_str()
            .and_then(canonical_workspace_file_watch_root)
            .is_some()
}

fn direct_root_changed(root: &Path) -> bool {
    root.to_str()
        .and_then(canonical_workspace_file_watch_root)
        .as_deref()
        != Some(root)
}

fn has_nested_scratch(path: &Path, roots: &BTreeSet<PathBuf>) -> bool {
    if !path
        .components()
        .any(|part| super::workspace_scratch_name(part.as_os_str()))
    {
        return false;
    }
    // A .tmp above the deepest selected workdir is just part of its name.
    let path = crate::paths::normalize_user_facing_path(path);
    for dir in path.ancestors() {
        if super::contains_root(roots, dir) {
            return false;
        }
        if dir.file_name().is_some_and(super::workspace_scratch_name) {
            return dir
                .parent()
                .is_some_and(|p| !super::contains_root(roots, p));
        }
    }
    false
}

struct Coverage<'a> {
    root: &'a Path,
    leaf_is_dir: bool,
}

// A recursive registration cannot be relied on to report changes beyond
// a junction or symlink. Retain the leaf result so the backstop needs
// just one metadata lookup for a still absent workdir.
fn covering_directory<'a>(
    path: &'a Path,
    desired: &Directories,
    _roots: &BTreeSet<PathBuf>,
) -> Option<Coverage<'a>> {
    let parent = path
        .ancestors()
        .skip(1)
        .find(|p| desired.contains_key(*p))?;
    #[cfg(windows)]
    if let Some(child) = path.ancestors().find(|p| p.parent() == Some(parent))
        && let Some(owner) = parent.ancestors().find(|p| _roots.contains(*p))
        && workspace_ignore_rule(child, owner).is_some()
    {
        // A missing request below a skipped directory cannot rely on an event.
        return None;
    }
    let mut leaf_is_dir = false;
    for entry in path.ancestors().take_while(|p| *p != parent) {
        match std::fs::symlink_metadata(entry) {
            Ok(meta) if !workspace_path_is_link_or_reparse(entry, &meta) => {
                if entry == path {
                    leaf_is_dir = meta.is_dir();
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some(Coverage {
        root: parent,
        leaf_is_dir,
    })
}

struct MissingDirectory {
    path: PathBuf,
    covering: Option<PathBuf>,
}

#[derive(Default)]
pub(super) struct WatchPlan {
    desired: Directories,
    missing: BTreeMap<PathBuf, Vec<MissingDirectory>>,
    redirects: Redirects,
    // A target with no redirects is a direct nested ignore exception.
    batch_roots: Redirects,
    lost_roots: BTreeSet<PathBuf>,
    installed: Directories,
    next_probe: Option<Instant>,
}

impl WatchPlan {
    pub(super) fn changed(
        &mut self,
        now: Instant,
        batch: &[(PathBuf, WorkspaceDirtyFact)],
        roots: &BTreeSet<PathBuf>,
    ) -> bool {
        let probe_due = self.next_probe.is_none_or(|deadline| now >= deadline);
        if probe_due && self.probe(now) {
            return true;
        }
        // Only scratch below an ordinary subdirectory can become hidden
        // when a workdir points there. An alias outside the watched tree
        // need not share any prefix with its new destination. For this
        // batch alone recheck distinct requests, including returning links.
        if batch
            .iter()
            .any(|(path, fact)| !fact.covers_watched_root && has_nested_scratch(path, roots))
        {
            return self
                .missing
                .values()
                .flatten()
                .any(|entry| (!probe_due || self.covered(entry)) && now_resolves(&entry.path))
                || (!probe_due && self.redirects.values().flatten().any(|r| r.changed()))
                || roots.iter().any(|root| {
                    !(probe_due && self.desired.contains_key(root))
                        && self.batch_roots.get(root).is_none_or(Vec::is_empty)
                        && direct_root_changed(root)
                });
        }
        self.batch_roots_changed(batch, probe_due)
    }

    fn covered(&self, entry: &MissingDirectory) -> bool {
        entry
            .covering
            .as_ref()
            .is_some_and(|p| self.installed.contains_key(p))
    }

    // The short probe handles physical registrations, redirects and
    // uncovered missing paths. At the backstop also check for missed
    // changes under a recursive watch, including an ancestor becoming
    // a link while its requested descendant is still absent.
    pub(super) fn coverage_changed(&self, roots: &BTreeSet<PathBuf>) -> bool {
        roots.iter().any(|root| {
            !self.desired.contains_key(root)
                && self.batch_roots.get(root).is_none_or(Vec::is_empty)
                && nested_root_changed(root)
        }) || self.missing.values().flatten().any(|entry| {
            let coverage = covering_directory(&entry.path, &self.desired, roots);
            coverage.as_ref().map(|c| c.root) != entry.covering.as_deref()
                || (coverage.is_some_and(|c| c.leaf_is_dir)
                    && self.covered(entry)
                    && now_resolves(&entry.path))
        })
    }

    fn probe(&mut self, now: Instant) -> bool {
        // A refresh for an unrelated generation must not postpone this
        // physical check. Only the probe itself advances the deadline.
        self.next_probe = Some(now + RETRY);
        // Remember each observed loss through the scope read. The same
        // directory can be back by then, with the very same file ID.
        for (path, id) in &self.desired {
            if registration_changed(path, *id) {
                self.lost_roots.insert(path.clone());
            }
        }
        !self.lost_roots.is_empty()
            || self.redirects.values().flatten().any(|r| r.changed())
            || self
                .missing
                .values()
                .flatten()
                .any(|entry| !self.covered(entry) && now_resolves(&entry.path))
    }

    // A move can precede the namespace callback or redirect a link outside
    // the watched tree. Check intersecting targets once per batch. Physical
    // probes already check redirects, but skip pruned nested directories.
    fn batch_roots_changed(
        &self,
        batch: &[(PathBuf, WorkspaceDirtyFact)],
        redirects_probed: bool,
    ) -> bool {
        let targets = &self.batch_roots;
        if targets.is_empty() || batch.is_empty() {
            return false;
        }
        let mut checked = BTreeSet::new();
        for (path, fact) in batch {
            if fact.covers_watched_root || path.as_os_str().is_empty() {
                continue;
            }
            let path = crate::paths::normalize_user_facing_path(path);
            let owners = path
                .ancestors()
                .skip(1)
                .filter_map(|p| targets.get_key_value(p));
            // A coalesced marker can also cover the selected root itself.
            let covered = targets
                .range::<PathBuf, _>(&path..)
                .take_while(|(p, _)| p.starts_with(&path));
            for (target, redirects) in owners.chain(covered) {
                if !checked.insert(target) {
                    continue;
                }
                // A stable redirect also confirms its canonical target.
                let changed = if redirects.is_empty() {
                    direct_root_changed(target)
                } else {
                    !redirects_probed && redirects.iter().any(|r| r.changed())
                };
                if changed {
                    return true;
                }
            }
        }
        false
    }

    // Folded keys only nominate candidates. Check the actual requests
    // before a hint can trigger a fresh traversal of sessions.
    pub(super) fn resolution_changed(
        &self,
        hints: &BTreeMap<PathBuf, ResolutionHint>,
        roots: &BTreeSet<PathBuf>,
    ) -> bool {
        hints.iter().any(|(hint, kind)| match kind {
            ResolutionHint::Exact => self
                .missing
                .get(hint)
                .is_some_and(|paths| paths.iter().any(|entry| now_resolves(&entry.path))),
            ResolutionHint::Subtree => {
                self.redirects
                    .range::<PathBuf, _>(hint..)
                    .take_while(|(key, _)| key.starts_with(hint))
                    .any(|(_, paths)| paths.iter().any(|r| r.changed()))
                    || self
                        .missing
                        .range::<PathBuf, _>(hint..)
                        .take_while(|(key, _)| key.starts_with(hint))
                        .any(|(_, paths)| {
                            paths.iter().any(|entry| {
                                now_resolves(&entry.path)
                                    || (entry.covering.is_some()
                                        && covering_directory(&entry.path, &self.desired, roots)
                                            .is_none())
                            })
                        })
            }
        })
    }

    pub(super) fn update(
        &mut self,
        roots: &BTreeSet<PathBuf>,
        requests: WatchRequests,
        lost_roots: BTreeSet<PathBuf>,
    ) {
        self.lost_roots.extend(lost_roots);
        #[cfg(not(windows))]
        let physical =
            super::prune_nested_workspace_file_watch_roots(roots.iter().cloned().collect());
        #[cfg(windows)]
        let physical = split::anchors(roots);
        self.desired = physical
            .into_iter()
            .map(|path| {
                let id = open_directory(&path).as_ref().and_then(directory_identity);
                (path, id)
            })
            .collect();
        self.missing.clear();
        self.redirects = requests.redirects;
        self.batch_roots.clear();
        for redirect in self.redirects.values().flatten() {
            self.batch_roots
                .entry(redirect.target.clone())
                .or_default()
                .push(redirect.clone());
        }
        // A selected workdir may be the only reason a scratch path is
        // visible. Losing an ordinary direct root needs no batch lookup.
        for root in roots {
            if (cfg!(windows) || !self.desired.contains_key(root))
                && root.ancestors().skip(1).any(|outer| {
                    roots.contains(outer) && workspace_ignore_rule(root, outer).is_some()
                })
            {
                self.batch_roots.entry(root.clone()).or_default();
            }
        }
        for path in requests.unresolved {
            self.missing
                .entry(resolution_key(&path).into_owned())
                .or_default()
                .push(MissingDirectory {
                    covering: covering_directory(&path, &self.desired, roots)
                        .map(|c| c.root.to_owned()),
                    path,
                });
        }
    }

    // Backend acknowledgements may block. The caller owns both sets on
    // the watch thread, with no live, pending or application locks held.
    pub(super) fn reconcile(&mut self, mut apply: impl FnMut(&Path, Registration) -> bool) -> bool {
        self.installed.retain(|path, id| {
            // A backend removal takes precedence over a reused file ID.
            if !self.lost_roots.contains(path) && self.desired.get(path) == Some(id) {
                return true;
            }
            apply(path, Registration::Remove);
            false
        });
        self.lost_roots.clear();
        for (path, id) in &self.desired {
            if !self.installed.contains_key(path) && apply(path, Registration::Install) {
                self.installed.insert(path.clone(), *id);
            }
        }
        self.installed.len() != self.desired.len()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Registration {
    Install,
    Remove,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::normalize_user_facing_path;
    use crate::test_support::temp_root::TestTempRoot;
    use crate::workspace_watch::{
        TEST_WATCH_SCOPE_VISITS, TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS, WATCH_BACKSTOP,
        WorkspacePendingChanges, WorkspaceWatchSnapshot,
    };
    use std::fs;
    use std::sync::{Arc, Mutex};

    #[test]
    fn linked_workdir_recovers_from_absence_and_tracks_target_changes() {
        use Registration::{Install, Remove};

        let temp = TestTempRoot::create("watch-link");
        let parent = normalize_user_facing_path(&fs::canonicalize(temp.path()).unwrap());
        let root = parent.join("project");
        let outside = parent.join("outside");
        let other = parent.join("other");
        let first = outside.join("workdir");
        let second = other.join("workdir");
        let link = root.join(".tmp").join("link");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::create_dir_all(&second).unwrap();
        let unlink = |link: &Path| {
            #[cfg(windows)]
            fs::remove_dir(link).unwrap();
            #[cfg(unix)]
            fs::remove_file(link).unwrap();
        };
        let state = crate::tests::test_app_state();
        let mut changes = WorkspacePendingChanges::default();
        {
            let mut inner = state.inner.lock().unwrap();
            for workdir in [&root, &link.join("workdir")] {
                inner.create_session(
                    crate::wire::Agent::Codex,
                    None,
                    workdir.to_string_lossy().into_owned(),
                    None,
                    None,
                );
            }
            changes.live_watch_roots = Some(Arc::clone(&inner.workspace_watch_live_roots));
        }
        let pending = Mutex::new(changes);
        let mut snapshot = WorkspaceWatchSnapshot::default();
        let mut refresh = |now| {
            let mut actions = Vec::new();
            if snapshot.refresh(&state, &pending, now) {
                assert!(!snapshot.plan.reconcile(|path, action| {
                    actions.push((path.to_owned(), action));
                    true
                }));
            }
            actions
        };
        let mut now = Instant::now();
        assert_eq!(refresh(now), [(root.clone(), Install)]);
        // The workdir is initially covered. A missed link creation moves
        // it beyond the recursive watch while it is still absent.
        crate::tests::fixture_link_directory(&link, &outside);
        now += WATCH_BACKSTOP;
        assert!(refresh(now).is_empty());
        fs::create_dir(&first).unwrap();
        now += RETRY;
        assert_eq!(refresh(now), [(first.clone(), Install)]);

        // Both physical registrations are probed. Only the redirected
        // request needs another logical root lookup.
        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        TEST_PHYSICAL_PROBES.set(0);
        now += RETRY;
        assert!(refresh(now).is_empty());
        assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
        assert_eq!(TEST_PHYSICAL_PROBES.get(), 2);
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 1);

        // Both targets stay present. Only the requested path changes meaning.
        unlink(&link);
        crate::tests::fixture_link_directory(&link, &other);
        now += RETRY;
        let on_probe = refresh(now);

        // A namespace event on the junction can also arrive between probes.
        unlink(&link);
        crate::tests::fixture_link_directory(&link, &outside);
        let event = notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::Any))
            .add_path(link.clone());
        let (_, wake) = super::super::ingest_workspace_notify_event(&pending, Ok(event), now);
        let on_event = refresh(now);
        unlink(&link);
        assert_eq!(
            on_probe,
            [(first.clone(), Remove), (second.clone(), Install)]
        );
        assert!(wake);
        assert!(pending.lock().unwrap().take().is_empty());
        assert_eq!(on_event, [(second, Remove), (first, Install)]);

        // This alias is outside the watched tree. Only file writes under
        // the old target arrive, with no namespace event or retry tick.
        let alias = parent.join("alias");
        let old = root.join(".tmp").join("old");
        fs::create_dir(&old).unwrap();
        crate::tests::fixture_link_directory(&alias, &old);
        state.inner.lock().unwrap().create_session(
            crate::wire::Agent::Codex,
            None,
            alias.to_string_lossy().into_owned(),
            None,
            None,
        );
        refresh(now);
        let buffer = |paths: &[PathBuf]| {
            for path in paths {
                fs::write(path, "change").unwrap();
                let event = notify::Event::new(notify::EventKind::Modify(
                    notify::event::ModifyKind::Data(notify::event::DataChange::Any),
                ))
                .add_path(path.clone());
                assert!(super::super::ingest_workspace_notify_event(&pending, Ok(event), now).1);
            }
            pending.lock().unwrap().take()
        };
        let drain = |snapshot: &mut WorkspaceWatchSnapshot, paths: &[PathBuf]| {
            let batch = buffer(paths);
            snapshot.refresh_for_batch(&state, &pending, now, &batch);
            state.process_workspace_dirty_batch_with_roots(batch, &snapshot.roots)
        };
        let files = [old.join("a.rs"), old.join("b.rs")];
        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        assert_eq!(drain(&mut snapshot, &[root.join("plain.rs")]).len(), 1);
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);
        assert_eq!(drain(&mut snapshot, &files).len(), 2);
        assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 1);

        unlink(&alias);
        crate::tests::fixture_link_directory(&alias, &other);
        super::super::TEST_WATCH_ATTRIBUTION_VISITS.set(0);
        let stale = drain(&mut snapshot, &files[..1]);
        unlink(&alias);
        assert!(stale.is_empty());
        assert_eq!(super::super::TEST_WATCH_ATTRIBUTION_VISITS.get(), 0);

        // Move a direct workdir below .tmp (independently watched on Windows)
        // after ingress, before the rename callback, both between and on probes.
        state.inner.lock().unwrap().create_session(
            crate::wire::Agent::Codex,
            None,
            old.to_string_lossy().into_owned(),
            None,
            None,
        );
        let assert_direct_registrations = |snapshot: &mut WorkspaceWatchSnapshot| {
            let mut installed = Vec::new();
            assert!(!snapshot.plan.reconcile(|path, action| {
                assert_eq!(action, Install);
                installed.push(path.to_owned());
                true
            }));
            #[cfg(windows)]
            assert_eq!(installed, [root.clone(), old.clone()]);
            #[cfg(not(windows))]
            assert_eq!(installed, [root.clone()]);
        };
        let moved = parent.join("moved");
        for tick in [now, now + RETRY] {
            let mut direct = WorkspaceWatchSnapshot::default();
            assert!(direct.refresh(&state, &pending, now));
            assert_direct_registrations(&mut direct);
            let batch = buffer(&files[..1]);
            fs::rename(&old, &moved).unwrap();
            direct.refresh_for_batch(&state, &pending, tick, &batch);
            let publication = state.process_workspace_dirty_batch_with_roots(batch, &direct.roots);
            assert!(publication.is_empty());
            assert_eq!(super::super::TEST_WATCH_ATTRIBUTION_VISITS.get(), 0);
            fs::rename(&moved, &old).unwrap();
            assert!(!direct.roots.contains(&old));
            assert!(direct.refresh(&state, &pending, tick + WATCH_BACKSTOP));
            assert!(direct.roots.contains(&old));
        }

        // Under a recursive watch, data can arrive before the notification
        // about the returned directory. Its own scratch must stay hidden.
        let nested = root.join("nested");
        state.inner.lock().unwrap().create_session(
            crate::wire::Agent::Codex,
            None,
            nested.to_string_lossy().into_owned(),
            None,
            None,
        );
        let mut direct = WorkspaceWatchSnapshot::default();
        assert!(direct.refresh(&state, &pending, now));
        assert_direct_registrations(&mut direct);
        assert!(!direct.roots.contains(&nested));
        let scratch = nested.join(".tmp");
        fs::create_dir_all(&scratch).unwrap();
        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        assert_eq!(drain(&mut direct, &[nested.join("first.rs")]).len(), 1);
        assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);
        super::super::TEST_WATCH_ATTRIBUTION_VISITS.set(0);
        assert!(drain(&mut direct, &[scratch.join("log")]).is_empty());
        assert!(direct.roots.contains(&nested));
        assert_eq!(super::super::TEST_WATCH_ATTRIBUTION_VISITS.get(), 0);

        // A missing request can also return as a link outside the recursive
        // watch. Only notifications from its physical target reach us.
        let target = root.join("linked");
        let logs = target.join(".tmp");
        fs::create_dir_all(&logs).unwrap();
        // The nested .tmp is visible until the link returns. Checking two
        // paths together must cost no more root resolutions than one.
        let files = [logs.join("a"), logs.join("b")];
        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        assert_eq!(drain(&mut direct, &files[..1]).len(), 1);
        let one = TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.replace(0);
        assert_eq!(drain(&mut direct, &files).len(), 2);
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), one);
        assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
        crate::tests::fixture_link_directory(&alias, &target);
        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        let source = target.join("first.rs");
        let visible = drain(&mut direct, std::slice::from_ref(&source));
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].path, source.to_string_lossy());
        assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);
        super::super::TEST_WATCH_ATTRIBUTION_VISITS.set(0);
        let hidden = drain(&mut direct, &files);
        unlink(&alias);
        assert!(hidden.is_empty());
        assert!(direct.roots.contains(&target));
        assert_eq!(super::super::TEST_WATCH_ATTRIBUTION_VISITS.get(), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn stable_public_directory_alias_keeps_its_registration_across_probes() {
        let path = canonical_workspace_file_watch_root("/tmp").unwrap();
        assert_eq!(path, Path::new("/tmp"));
        let mut plan = WatchPlan::default();
        let roots = BTreeSet::from([path.clone()]);
        plan.update(&roots, WatchRequests::default(), BTreeSet::new());
        assert!(!plan.reconcile(|root, action| {
            assert_eq!((root, action), (path.as_path(), Registration::Install));
            true
        }));
        let now = Instant::now();
        for tick in [now, now + RETRY] {
            assert!(!plan.changed(tick, &[], &roots));
            assert!(!plan.reconcile(|_, action| panic!("unexpected {action:?}")));
        }
    }

    #[test]
    fn lost_registration_is_replaced_without_a_generation_change_or_backend_notification() {
        let temp = TestTempRoot::create("watch-replace");
        let parent = normalize_user_facing_path(&fs::canonicalize(temp.path()).unwrap());
        let container = parent.join("container");
        let path = container.join("nested").join("project");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let state = crate::tests::test_app_state();
        let mut changes = WorkspacePendingChanges::default();
        {
            let mut inner = state.inner.lock().unwrap();
            inner.create_session(
                crate::wire::Agent::Codex,
                None,
                path.to_string_lossy().into_owned(),
                None,
                None,
            );
            changes.live_watch_roots = Some(Arc::clone(&inner.workspace_watch_live_roots));
        }
        let pending = Mutex::new(changes);
        let mut snapshot = WorkspaceWatchSnapshot::default();
        let mut now = Instant::now();
        let reconcile = |snapshot: &mut WorkspaceWatchSnapshot, fail_install: bool| {
            let mut actions = Vec::new();
            let retry = snapshot.plan.reconcile(|root, action| {
                assert_eq!(root, path);
                let success = action != Registration::Install || !fail_install;
                actions.push(action);
                success
            });
            (actions, retry)
        };
        use Registration::{Install, Remove};
        // No ancestor can tell us when a workdir missing at boot appears.
        assert!(snapshot.refresh(&state, &pending, now));
        assert_eq!(reconcile(&mut snapshot, false), (vec![], false));
        fs::create_dir(&path).unwrap();
        now += RETRY;
        assert!(snapshot.refresh(&state, &pending, now));
        assert_eq!(reconcile(&mut snapshot, false), (vec![Install], false));

        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        now += RETRY;
        assert!(!snapshot.refresh(&state, &pending, now));
        assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);

        // The path is present on both ticks, but the watch covered the old directory.
        fs::rename(&path, parent.join("moved")).unwrap();
        fs::create_dir(&path).unwrap();
        now += RETRY;
        assert!(snapshot.refresh(&state, &pending, now));
        assert_eq!(
            reconcile(&mut snapshot, true),
            (vec![Remove, Install], true)
        );
        assert_eq!(reconcile(&mut snapshot, false), (vec![Install], false));

        // A second, healthy registration must not churn when the backend
        // silently drops the first. Its addition must not delay the probe.
        let healthy = parent.join("healthy");
        fs::create_dir(&healthy).unwrap();
        state.inner.lock().unwrap().create_session(
            crate::wire::Agent::Codex,
            None,
            healthy.to_string_lossy().into_owned(),
            None,
            None,
        );
        assert!(snapshot.refresh(&state, &pending, now + RETRY / 2));
        let mut actions = Vec::new();
        assert!(!snapshot.plan.reconcile(|root, action| {
            actions.push((root.to_path_buf(), action));
            true
        }));
        assert_eq!(actions, [(healthy, Install)]);

        // No backend notification. Restore the original directory with
        // the same identity after a probe observed its absence.
        fs::rename(&path, parent.join("away")).unwrap();
        now += RETRY;
        assert!(snapshot.refresh(&state, &pending, now));
        assert_eq!(reconcile(&mut snapshot, false), (vec![Remove], false));

        // Neither the historical workdir nor its healthy sibling needs a
        // new scope lookup while the first stays absent, even at backstop.
        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        for step in [RETRY, RETRY, WATCH_BACKSTOP] {
            now += step;
            assert!(!snapshot.refresh(&state, &pending, now));
        }
        assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);
        assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);

        fs::rename(parent.join("away"), &path).unwrap();
        now += RETRY;
        assert!(snapshot.refresh(&state, &pending, now));
        assert_eq!(reconcile(&mut snapshot, false), (vec![Install], false));
        assert!(snapshot.roots.contains(&path));
        assert_eq!(reconcile(&mut snapshot, false), (vec![], false));

        // A directory may even return between the probe and the scope
        // read it triggered. No backend event identifies that loss.
        fs::rename(&path, parent.join("away")).unwrap();
        now += RETRY;
        assert!(snapshot.plan.changed(now, &[], &snapshot.roots));
        fs::rename(parent.join("away"), &path).unwrap();
        snapshot
            .plan
            .update(&snapshot.roots, WatchRequests::default(), BTreeSet::new());
        assert_eq!(
            reconcile(&mut snapshot, false),
            (vec![Remove, Install], false)
        );
        assert_eq!(reconcile(&mut snapshot, false), (vec![], false));

        // A backend removal can arrive after the path has returned with
        // the same identity. Simulate that observation without inode races.
        for kind in [
            notify::EventKind::Remove(notify::event::RemoveKind::Folder),
            notify::EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::From,
            )),
        ] {
            let event = notify::Event::new(kind).add_path(path.clone());
            pending.lock().unwrap().ingest(Ok(event), now);
            assert!(snapshot.refresh(&state, &pending, now));
            assert_eq!(
                reconcile(&mut snapshot, false),
                (vec![Remove, Install], false)
            );
            assert_eq!(reconcile(&mut snapshot, false), (vec![], false));
        }

        // No namespace event. Move either the watched directory or its
        // ancestor and leave a link to the same directory at the old name.
        // The backend needs the new prefix, even if the file ID is stable.
        let mut refresh = || {
            now += RETRY;
            let mut actions = Vec::new();
            if snapshot.refresh(&state, &pending, now) {
                assert!(!snapshot.plan.reconcile(|root, action| {
                    actions.push((root.to_path_buf(), action));
                    true
                }));
            }
            actions
        };
        for original in [&path, &container] {
            let moved = parent.join("relocated");
            let target = moved.join(path.strip_prefix(original).unwrap());
            fs::rename(original, &moved).unwrap();
            crate::tests::fixture_link_directory(original, &moved);
            let actions = refresh();
            #[cfg(windows)]
            fs::remove_dir(original).unwrap();
            #[cfg(unix)]
            fs::remove_file(original).unwrap();
            assert_eq!(actions, [(path.clone(), Remove), (target.clone(), Install)]);

            // Start each move with a direct registration and a healthy sibling.
            fs::rename(&moved, original).unwrap();
            assert_eq!(refresh(), [(target, Remove), (path.clone(), Install)]);
        }
    }
}
