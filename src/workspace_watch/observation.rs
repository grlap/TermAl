// Drains coalesced workspace watcher batches into UI file-change publications
// and active-turn file-change summaries. Workspace watcher events never veto
// Engram source evidence or test verification credit.

use super::{
    WorkspaceBatchMetadataCache, classify_workspace_path, workspace_directory_metadata_hint_cached,
    workspace_file_changes_from_path,
};
#[cfg(test)]
use super::{
    WorkspaceFileWatchScope, collect_workspace_file_watch_scopes, ingest_workspace_notify_event,
};
use crate::api::{WorkspaceFileChangeEvent, WorkspaceFileChangeKind};
use crate::paths::normalize_user_facing_path;
use crate::state::AppState;
use crate::workspace_watch::WorkspaceDirtyBatch;
#[cfg(test)]
use crate::workspace_watch::WorkspacePendingChanges;
use std::collections::BTreeSet;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::{Arc, Mutex};

impl AppState {
    #[cfg(test)]
    pub(crate) fn process_workspace_dirty_batch(
        &self,
        batch: WorkspaceDirtyBatch,
    ) -> Vec<WorkspaceFileChangeEvent> {
        if batch.is_empty() {
            return Vec::new();
        }
        let roots = collect_workspace_file_watch_scopes(self)
            .into_iter()
            .map(|scope| scope.root_path)
            .collect();
        self.process_workspace_dirty_batch_with_roots(batch, &roots)
    }

    pub(crate) fn process_workspace_dirty_batch_with_roots(
        &self,
        batch: WorkspaceDirtyBatch,
        roots: &BTreeSet<PathBuf>,
    ) -> Vec<WorkspaceFileChangeEvent> {
        let batch = batch.confirm_provisional(roots);
        if batch.is_empty() {
            return Vec::new();
        }
        let mut metadata_cache = WorkspaceBatchMetadataCache::from_batch(&batch);
        let mut publication = Vec::new();
        for (path, fact) in batch {
            // Re-resolving scopes cannot erase the ingress coverage of a
            // removed selected root. Unknown ingress scopes still use the
            // current-state ignore decision.
            if !fact.covers_watched_root {
                let normalized = normalize_user_facing_path(&path);
                if classify_workspace_path(&normalized, roots, None).is_err() {
                    continue;
                }
            }
            if fact.kind != WorkspaceFileChangeKind::Subtree
                && fact.raw_kind.as_ref().is_some_and(|kind| {
                    workspace_directory_metadata_hint_cached(kind, &path, &mut metadata_cache)
                })
            {
                continue;
            }
            // No scope fan-out: consumers match the source path themselves.
            let changes = workspace_file_changes_from_path(&path, fact.kind, &[]);
            publication.extend(changes);
        }
        let publication = self.filter_workspace_publication(publication);
        self.record_active_turn_file_changes(&publication);
        self.publish_workspace_files_changed(publication.clone());
        publication
    }

    // Test entrypoint through the production ingress, drain and publication
    // handoff.
    #[cfg(test)]
    pub(crate) fn process_workspace_watch_event(
        &self,
        event: &notify::Event,
        scopes: &[WorkspaceFileWatchScope],
    ) -> Vec<WorkspaceFileChangeEvent> {
        let mut pending = WorkspacePendingChanges::default();
        pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
        let live_roots = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            Arc::clone(&inner.workspace_watch_live_roots)
        };
        pending.live_watch_roots = Some(live_roots);
        let pending = Mutex::new(pending);
        let _ =
            ingest_workspace_notify_event(&pending, Ok(event.clone()), std::time::Instant::now());
        let batch = pending.lock().expect("test pending mutex").take();
        self.process_workspace_dirty_batch(batch)
    }
}
