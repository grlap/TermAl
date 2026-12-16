// Split out of src/state/sse_broadcast.rs (record_active_turn_file_changes).
// Owns watcher attribution: freeze owners under StateInner, resolve paths
// off-lock, then consume each capture once. Does not own watcher dedup,
// which remains in src/workspace_watch/.
// No durable queue or filesystem authority is introduced. Publication anchors
// live only as long as the turn or its captures.

use crate::api::{FileChangeSummaryEntry, WorkspaceFileChangeEvent, WorkspaceFileChangeKind};
use crate::engram::check::{engram_path_key, engram_path_within};
use crate::engram::host_adapter::EngramAuthorityStoreKey;
use crate::engram::source::EngramTurnSourceRoot;
use crate::messages::{
    file_change_summary_title, push_active_turn_file_changes_on_record, push_message_on_record,
};
use crate::paths::{normalize_path_best_effort, normalize_user_facing_path};
use crate::session::RuntimeToken;
use crate::state::{AppState, FileChangeTrackingDiagnostic, PersistRequest, SessionRecord};
use crate::turns::{LOCAL_REMOTE_ID, stamp_now};
use crate::wire::{Author, Message};
use crate::workspace_watch::{
    WORKSPACE_PUBLICATION_ENTRIES, WORKSPACE_PUBLICATION_PATH_BYTES, bound_workspace_publication,
    merge_workspace_file_change_kind, workspace_ignored_changes,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub(crate) struct FileChangeTrackingLifetime {
    pub(crate) incarnation: Uuid,
    prompt_anchor: Option<(String, usize)>,
    // Explicit count of live watcher captures (`FileChangeOwnerCapture`),
    // distinct from `Arc::strong_count` so immutable SSE session snapshots
    // cloning `SessionRecord` never masquerade as in-flight captures.
    active_captures: AtomicUsize,
    // Accessed only while StateInner is held. Captures retain this Arc after a
    // successor replaces the record's lifetime, without retaining the session.
    pub(crate) publication: Mutex<FileChangeTrackingPublication>,
}

/// RAII token tracking one in-flight watcher capture against a
/// `FileChangeTrackingLifetime`.
pub(crate) struct FileChangeCaptureGuard {
    tracking: Arc<FileChangeTrackingLifetime>,
}

impl Drop for FileChangeCaptureGuard {
    fn drop(&mut self) {
        self.tracking.active_captures.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
pub(crate) struct FileChangeTrackingPublication {
    pub(crate) completed: bool,
    // The observation close consumes the live trace before file tracking
    // completes. Keep its scope for in-flight captures and debounced events.
    closed_scope: Option<FileChangeTrackingScope>,
    pub(crate) late_summary_id: Option<String>,
    pub(crate) observed_changes: usize,
    pub(crate) bounded: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct FileChangeTrackingScope {
    naming: Option<(EngramAuthorityStoreKey, String)>,
    source_root: Option<EngramTurnSourceRoot>,
}

impl FileChangeTrackingScope {
    fn from_record(record: &SessionRecord) -> Self {
        Self {
            naming: record.engram.observed_naming_identity(),
            source_root: record.engram.observed_source_root().cloned(),
        }
    }

    fn for_tracking(record: &SessionRecord) -> Self {
        // A live trace still owns the scope: changes to its claim, store or
        // seal must invalidate an older capture. Fall back only after close.
        if record.engram.unadmitted_active_turn.is_none()
            && let Some(scope) = record.file_change_tracking.as_ref().and_then(|tracking| {
                tracking
                    .publication
                    .lock()
                    .expect("file tracking mutex poisoned")
                    .closed_scope
                    .clone()
            })
        {
            return scope;
        }
        Self::from_record(record)
    }
}

pub(crate) fn freeze_active_turn_file_change_scope(record: &mut SessionRecord) {
    if record.file_change_tracking.is_none() && record.active_turn_start_message_count.is_none() {
        return;
    }
    let scope = FileChangeTrackingScope::from_record(record);
    let tracking = record
        .file_change_tracking
        .get_or_insert_with(|| Arc::new(FileChangeTrackingLifetime::new(None)));
    tracking
        .publication
        .lock()
        .expect("file tracking mutex poisoned")
        .closed_scope = Some(scope);
}

impl FileChangeTrackingLifetime {
    pub(crate) fn new(prompt_anchor: Option<(String, usize)>) -> Self {
        Self {
            incarnation: Uuid::new_v4(),
            prompt_anchor,
            active_captures: AtomicUsize::new(0),
            publication: Mutex::new(FileChangeTrackingPublication::default()),
        }
    }

    pub(crate) fn acquire_capture(self: &Arc<Self>) -> FileChangeCaptureGuard {
        self.active_captures.fetch_add(1, Ordering::AcqRel);
        FileChangeCaptureGuard {
            tracking: Arc::clone(self),
        }
    }

    pub(crate) fn has_active_captures(&self) -> bool {
        self.active_captures.load(Ordering::Acquire) > 0
    }
}

struct FileChangeOwnerCapture {
    session_id: String,
    tracking: Arc<FileChangeTrackingLifetime>,
    _capture_guard: FileChangeCaptureGuard,
    turn_generation: u64,
    start_count: Option<usize>,
    grace_deadline: Option<std::time::Instant>,
    captured_at: std::time::Instant,
    runtime: Option<RuntimeToken>,
    stop_generation: u64,
    stop_in_progress: bool,
    reset_required: bool,
    paused: bool,
    workdir: String,
    naming: Option<(EngramAuthorityStoreKey, String)>,
    source_root: Option<EngramTurnSourceRoot>,
    delete_requested: bool,
}

/// Whole-transcript turn boundary for watcher ownership checks, invariant under
/// transcript-window hydration that prepends older durable messages and shifts
/// the resident-relative `active_turn_start_message_count`.
fn absolute_turn_start_message_count(record: &SessionRecord) -> Option<usize> {
    record
        .active_turn_start_message_count
        .map(|start| record.message_start_index.saturating_add(start))
}

impl FileChangeOwnerCapture {
    fn from_record(record: &mut SessionRecord, captured_at: std::time::Instant) -> Self {
        let scope = FileChangeTrackingScope::for_tracking(record);
        let tracking = record.file_change_tracking.get_or_insert_with(|| {
            // Older/manual tracking setups have no prompt anchor. They still
            // acquire a non-reused process-local lifetime on first capture.
            Arc::new(FileChangeTrackingLifetime::new(None))
        });
        let tracking = Arc::clone(tracking);
        let capture_guard = tracking.acquire_capture();
        Self {
            session_id: record.session.id.clone(),
            tracking,
            _capture_guard: capture_guard,
            turn_generation: record.active_turn_generation,
            start_count: absolute_turn_start_message_count(record),
            grace_deadline: record.active_turn_file_change_grace_deadline,
            captured_at,
            runtime: record.runtime.runtime_token(),
            stop_generation: record.runtime_stop_generation,
            stop_in_progress: record.runtime_stop_in_progress,
            reset_required: record.runtime_reset_required,
            paused: record.orchestrator_auto_dispatch_blocked,
            workdir: record.session.workdir.clone(),
            naming: scope.naming,
            source_root: scope.source_root,
            delete_requested: record.engram.observation_delete_requested,
        }
    }

    fn still_owns(&self, record: &SessionRecord) -> bool {
        let scope = FileChangeTrackingScope::for_tracking(record);
        let completed = self
            .tracking
            .publication
            .lock()
            .expect("file tracking mutex poisoned")
            .completed;
        record.is_local_session()
            && record
                .file_change_tracking
                .as_ref()
                .is_some_and(|tracking| tracking.incarnation == self.tracking.incarnation)
            && record.active_turn_generation == self.turn_generation
            && record.session.workdir == self.workdir
            && record.runtime_stop_generation == self.stop_generation
            && record.runtime_stop_in_progress == self.stop_in_progress
            && record.runtime_reset_required == self.reset_required
            && record.orchestrator_auto_dispatch_blocked == self.paused
            && scope.naming == self.naming
            && scope.source_root == self.source_root
            && record.engram.observation_delete_requested == self.delete_requested
            && (record.runtime.runtime_token() == self.runtime
                || (completed && record.runtime.runtime_token().is_none()))
            && (absolute_turn_start_message_count(record) == self.start_count
                || (completed && record.active_turn_start_message_count.is_none()))
            && self
                .tracking
                .prompt_anchor
                .as_ref()
                .is_none_or(|(id, position)| {
                    // Persistence trims only the resident prefix. The original
                    // global position then still anchors this unchanged lifetime.
                    // A resident removal/replacement must continue to refuse it.
                    *position < record.message_start_index
                        || record
                            .session
                            .messages
                            .get(*position - record.message_start_index)
                            .is_some_and(|message| message.id() == id)
                })
    }
}

#[cfg(test)]
pub(crate) fn file_change_owner_capture_still_owns_after(
    record: &mut SessionRecord,
    mutate: impl FnOnce(&mut SessionRecord),
) -> bool {
    let capture = FileChangeOwnerCapture::from_record(record, std::time::Instant::now());
    mutate(record);
    capture.still_owns(record)
}

struct PreparedFileChange {
    path: String,
    kind: WorkspaceFileChangeKind,
    path_check: bool,
    matches: bool,
}

// Not Clone: applying consumes the owned batch, so the same capture cannot be
// replayed after kind merging or transcript publication.
struct PreparedFileChangeCapture {
    owner: FileChangeOwnerCapture,
    changes: Vec<PreparedFileChange>,
}

fn prepare_file_change_capture(
    owner: FileChangeOwnerCapture,
    changes: &[WorkspaceFileChangeEvent],
    scoped_paths: &HashSet<String>,
    normalized: &mut HashMap<String, PathBuf>,
    ignore_cache: &mut HashMap<String, HashSet<String>>,
    project_roots: &[PathBuf],
) -> PreparedFileChangeCapture {
    let ignored_workdir = ignore_cache
        .entry(owner.workdir.clone())
        .or_insert_with(|| workspace_ignored_changes(&owner.workdir, changes, project_roots))
        .clone();
    let ignored_source = owner
        .source_root
        .as_ref()
        .map(|root| {
            ignore_cache
                .entry(root.root.clone())
                .or_insert_with(|| workspace_ignored_changes(&root.root, changes, project_roots))
                .clone()
        })
        .unwrap_or_default();
    let root_key = owner
        .source_root
        .as_ref()
        .map(|root| engram_path_key(&normalize_user_facing_path(FsPath::new(&root.root))));
    let mut prepared = Vec::new();
    for change in changes {
        let path = change.path.trim();
        let subtree = change.kind == WorkspaceFileChangeKind::Subtree;
        if path.is_empty() && !subtree {
            continue;
        }
        let in_root = root_key.as_deref().is_some_and(|root| {
            let key = engram_path_key(&normalize_user_facing_path(FsPath::new(path)));
            engram_path_within(&key, root)
                || subtree && (path.is_empty() || engram_path_within(root, &key))
        });
        if !in_root
            && (change.session_id.is_none() && scoped_paths.contains(path)
                || change
                    .session_id
                    .as_deref()
                    .is_some_and(|id| id != owner.session_id))
        {
            continue;
        }
        let matches = if in_root {
            !ignored_source.contains(path)
        } else {
            let root = normalized
                .entry(owner.workdir.clone())
                .or_insert_with(|| normalize_path_best_effort(FsPath::new(&owner.workdir)))
                .clone();
            let candidate = normalized
                .entry(path.to_owned())
                .or_insert_with(|| normalize_path_best_effort(FsPath::new(path)));
            !ignored_workdir.contains(path)
                && (*candidate == root
                    || candidate.starts_with(&root)
                    || subtree && (path.is_empty() || root.starts_with(&*candidate)))
        };
        prepared.push(PreparedFileChange {
            // An empty subtree covers both the captured workdir and source
            // root, which need not overlap. Keep its scope-wide meaning.
            path: path.to_owned(),
            kind: change.kind,
            path_check: !in_root,
            matches,
        });
    }
    PreparedFileChangeCapture {
        owner,
        changes: prepared,
    }
}

fn merge_captured_file_changes(
    target: &mut BTreeMap<String, WorkspaceFileChangeKind>,
    captured: BTreeMap<String, WorkspaceFileChangeKind>,
) -> bool {
    for (path, kind) in captured {
        if target.iter().any(|(known, kind)| {
            *kind == WorkspaceFileChangeKind::Subtree
                && (known.is_empty() || FsPath::new(&path).starts_with(known))
        }) {
            continue;
        }
        if kind == WorkspaceFileChangeKind::Subtree {
            target.retain(|known, _| !path.is_empty() && !FsPath::new(known).starts_with(&path));
        }
        target
            .entry(path)
            .and_modify(|previous| {
                *previous = merge_workspace_file_change_kind(*previous, kind);
            })
            .or_insert(kind);
    }
    let oversized = target.len() > WORKSPACE_PUBLICATION_ENTRIES
        || target.keys().map(String::len).sum::<usize>() > WORKSPACE_PUBLICATION_PATH_BYTES;
    if oversized {
        let changes = std::mem::take(target)
            .into_iter()
            .map(|(path, kind)| WorkspaceFileChangeEvent {
                path,
                kind,
                root_path: None,
                session_id: None,
                mtime_ms: None,
                size_bytes: None,
            })
            .collect();
        let (bounded, _) = bound_workspace_publication(changes);
        target.extend(bounded.into_iter().map(|change| (change.path, change.kind)));
    }
    oversized
}

fn amend_late_file_change_summary(
    record: &mut SessionRecord,
    id: &str,
    captured: BTreeMap<String, WorkspaceFileChangeKind>,
) -> bool {
    let Some(index) =
        record.session.messages.iter().position(|message| {
            matches!(message, Message::FileChanges { .. }) && message.id() == id
        })
    else {
        return false;
    };
    let Message::FileChanges { files, title, .. } = &mut record.session.messages[index] else {
        unreachable!("selected file change summary");
    };
    let mut merged = files
        .iter()
        .map(|entry| (entry.path.clone(), entry.kind))
        .collect();
    let bounded = merge_captured_file_changes(&mut merged, captured);
    if let Some(tracking) = &record.file_change_tracking {
        tracking
            .publication
            .lock()
            .expect("file tracking mutex poisoned")
            .bounded |= bounded;
    }
    *files = merged
        .into_iter()
        .map(|(path, kind)| FileChangeSummaryEntry { path, kind })
        .collect();
    *title = file_change_summary_title(&record.file_change_tracking, files);
    record.mark_body_changed(id);
    true
}

fn publish_unresolved_file_change_capture(
    record: &mut SessionRecord,
    message_id: String,
    owner: &FileChangeOwnerCapture,
    captured: &BTreeMap<String, WorkspaceFileChangeKind>,
) {
    let mut bounded = BTreeMap::new();
    merge_captured_file_changes(&mut bounded, captured.clone());
    // Internal prompt/lifetime identifiers and runtime credentials stay off
    // the wire; the captured generation and scope identify retained evidence.
    let evidence = serde_json::json!({
        "turnGeneration": owner.turn_generation,
        "workdir": owner.workdir,
        "sourceRoot": owner.source_root.as_ref().map(|root| &root.root),
        "capturedDuring": if owner.start_count.is_some() { "active turn" } else { "completion grace window" },
        "graceRemainingMs": owner.grace_deadline.map(|deadline| deadline.saturating_duration_since(owner.captured_at).as_millis()),
        "files": bounded,
        "observedChanges": captured.len(),
    });
    push_message_on_record(
        record,
        Message::Markdown {
            id: message_id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            title: "Unresolved file changes".to_owned(),
            markdown: format!(
                "Watcher events matched the original turn's captured scope, but its ownership changed before path resolution finished. They were retained here without attributing them to the current turn.\n\n```json\n{}\n```",
                serde_json::to_string_pretty(&evidence).expect("file change evidence serializes")
            ),
        },
    );
}

impl AppState {
    pub(crate) fn record_file_change_captures(&self, changes: &[WorkspaceFileChangeEvent]) {
        if changes.is_empty() {
            return;
        }
        let preparation_started = std::time::Instant::now();
        let scoped_paths = changes
            .iter()
            .filter(|change| {
                change
                    .session_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
            })
            .map(|change| change.path.trim().to_owned())
            .collect();
        let mut diagnostic = FileChangeTrackingDiagnostic {
            preparation: preparation_started.elapsed(),
            input_changes: changes.len(),
            ..Default::default()
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        diagnostic.waited = inner.waited;
        let held_started = inner.acquired_at;
        let scan_started = std::time::Instant::now();
        let now = std::time::Instant::now();
        let mut owners = Vec::new();
        let project_roots = inner
            .projects
            .iter()
            .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
            .map(|project| normalize_user_facing_path(FsPath::new(&project.root_path)))
            .collect::<Vec<_>>();
        // Detach only rows this scan writes: a pending immutable state cut
        // shares every session row, so an unconditional mutable pass would
        // copy every session under StateInner.
        diagnostic.visited_sessions += inner.sessions.len();
        let candidate = |record: &SessionRecord| {
            #[cfg(test)]
            crate::workspace_watch::TEST_WATCH_ATTRIBUTION_VISITS.with(|n| n.set(n.get() + 1));
            record.is_local_session() && !record.hidden
        };
        for (_, record) in inner.sessions.matching_mut(|record| {
            candidate(record)
                && record.active_turn_start_message_count.is_none()
                && record
                    .active_turn_file_change_grace_deadline
                    .is_some_and(|deadline| now > deadline)
        }) {
            record.active_turn_file_change_grace_deadline = None;
        }
        for (_, record) in inner.sessions.matching_mut(|record| {
            candidate(record)
                && (record.active_turn_start_message_count.is_some()
                    || record
                        .active_turn_file_change_grace_deadline
                        .is_some_and(|deadline| now <= deadline))
        }) {
            diagnostic.eligible_sessions += 1;
            // Direct access: runtime bookkeeping must not stamp persist inputs.
            owners.push(FileChangeOwnerCapture::from_record(record, now));
        }
        let captured_sessions = owners
            .iter()
            .map(|owner| owner.session_id.clone())
            .collect::<Vec<_>>();
        diagnostic.scan_inclusive = scan_started.elapsed();
        let capture_held = held_started.elapsed();
        drop(inner);

        let preparation_started = std::time::Instant::now();
        let mut normalized = HashMap::new();
        let mut ignore_cache = HashMap::new();
        let captures = owners
            .into_iter()
            .map(|owner| {
                prepare_file_change_capture(
                    owner,
                    changes,
                    &scoped_paths,
                    &mut normalized,
                    &mut ignore_cache,
                    &project_roots,
                )
            })
            .collect::<Vec<_>>();
        diagnostic.preparation += preparation_started.elapsed();

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        diagnostic.waited += inner.waited;
        let held_started = inner.acquired_at;
        let mut publications = Vec::new();
        let mut deleted_owner_events = 0;
        let scan_started = std::time::Instant::now();
        for capture in captures {
            let owner = capture.owner;
            let mut matched = BTreeMap::new();
            for change in capture.changes {
                // Timings here measure only the frozen containment decision,
                // never canonicalization. It remains a subset of held scan.
                let started = std::time::Instant::now();
                let matches = change.matches;
                if change.path_check {
                    let elapsed = started.elapsed();
                    diagnostic.path_checks += 1;
                    diagnostic.path_checks_subset += elapsed;
                    diagnostic.path_check_max = diagnostic.path_check_max.max(elapsed);
                }
                if matches {
                    diagnostic.path_matches += 1;
                    matched
                        .entry(change.path)
                        .and_modify(|kind| {
                            *kind = merge_workspace_file_change_kind(*kind, change.kind);
                        })
                        .or_insert(change.kind);
                }
            }
            if matched.is_empty() {
                continue;
            }
            let Some(index) = inner
                .sessions
                .iter()
                .position(|record| record.session.id == owner.session_id && !record.hidden)
            else {
                deleted_owner_events += matched.len();
                continue;
            };
            let record = &mut inner.sessions[index];
            let still_owns = owner.still_owns(record);
            if still_owns {
                if let Some(tracking) = &record.file_change_tracking {
                    let mut publication = tracking
                        .publication
                        .lock()
                        .expect("file tracking mutex poisoned");
                    publication.observed_changes =
                        publication.observed_changes.saturating_add(matched.len());
                }
            }
            if !still_owns {
                publications.push((index, owner, matched, false));
            } else if record.active_turn_start_message_count.is_some() {
                let bounded =
                    merge_captured_file_changes(&mut record.active_turn_file_changes, matched);
                owner
                    .tracking
                    .publication
                    .lock()
                    .expect("file tracking mutex poisoned")
                    .bounded |= bounded;
            } else {
                // Eligibility was fixed at capture, not at delayed apply. A
                // concurrent capture may have consumed grace in the meantime.
                publications.push((index, owner, matched, true));
            }
        }
        diagnostic.scan_inclusive += scan_started.elapsed();
        let mut commit_error = None;
        if !publications.is_empty() {
            let summaries_started = std::time::Instant::now();
            for (index, owner, matched, late) in publications {
                let message_id = inner.next_message_id();
                let record = inner
                    .session_mut_by_index(index)
                    .expect("captured session still exists");
                let previous = owner
                    .tracking
                    .publication
                    .lock()
                    .expect("file tracking mutex poisoned")
                    .late_summary_id
                    .clone();
                if late && previous.is_none() {
                    let bounded = merge_captured_file_changes(&mut record.active_turn_file_changes, matched);
                    owner.tracking.publication.lock().expect("file tracking mutex poisoned").bounded |= bounded;
                    if push_active_turn_file_changes_on_record(record, message_id) {
                        diagnostic.late_summary_count += 1;
                    }
                    record.active_turn_file_change_grace_deadline = None;
                } else if late
                    && previous.as_deref().is_some_and(|id| {
                        record
                            .session
                            .messages
                            .iter()
                            .any(|message| matches!(message, Message::FileChanges { id: message_id, .. } if message_id == id))
                    })
                {
                    amend_late_file_change_summary(record, previous.as_deref().unwrap(), matched);
                } else {
                    publish_unresolved_file_change_capture(record, message_id, &owner, &matched);
                }
            }
            diagnostic.late_summaries = summaries_started.elapsed();
            diagnostic.commit_attempted = true;
            let started = std::time::Instant::now();
            commit_error = self.commit_locked(&mut inner).err();
            diagnostic.commit = started.elapsed();
            diagnostic.commit_failed = commit_error.is_some();
        }
        // Every capture has released its tracking now. One that held a
        // finished child through its recheck wakes another, whatever it matched.
        if captured_sessions
            .iter()
            .any(|session_id| inner.cold_transcripts.is_candidate(session_id))
        {
            let _ = self.persist_tx.send(PersistRequest::Delta);
        }
        let held_work = capture_held + held_started.elapsed();
        drop(inner);
        diagnostic.finish_held_work(held_work);
        self.inner.report_file_change_tracking(diagnostic);
        if deleted_owner_events != 0 {
            eprintln!(
                "file changes> discarded {deleted_owner_events} matched event(s): original owner was deleted"
            );
            #[cfg(test)]
            FILE_CHANGE_DELETED_OWNER_TEST_HOOK.with(|hook| {
                if let Some(hook) = hook.borrow().as_ref() {
                    hook(deleted_owner_events);
                }
            });
        }
        if let Some(err) = commit_error {
            eprintln!("state warning> failed to persist turn file-change attribution: {err:#}");
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static FILE_CHANGE_DELETED_OWNER_TEST_HOOK: std::cell::RefCell<Option<Box<dyn Fn(usize)>>> =
        const { std::cell::RefCell::new(None) };
}
