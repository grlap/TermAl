// Complete owner identity for ordinary observations. Legacy text is retained
// only for decoding saved requests/checkpoints; new captures never invent it.

use crate::capture_lifetime::without_capture_cancellation;
use crate::engram_check_paths::{engram_exact_path_key, engram_worktree_root_path};
use crate::engram_host_adapter::{EngramExecutionSourceBasis, engram_operation_timeout};
use crate::engram_host_launch::engram_host_workdir;
use crate::engram_source_command::{
    ENGRAM_SOURCE_COMMAND_BUDGET, ENGRAM_SOURCE_JSON_LIMIT, EngramSourcePhasePlan,
    engram_source_before_deadline, engram_source_now,
};
use crate::engram_source_id::EngramSourceId;
use crate::engram_source_observation_protocol::EngramMeasuredBaseline;
use crate::engram_source_owner::{engram_source_owner_observe_with, engram_source_owner_run};
use crate::engram_source_roots::{EngramBasisPlace, engram_source_root_common_dir};
use crate::engram_unadmitted_capture::EngramRuntimeClosingScope;
use crate::engram_unadmitted_observation::{
    ENGRAM_OBSERVATION_MAX_SOURCE_BYTES, engram_observation_text,
};
#[cfg(test)]
use crate::source_capture::SourceBasisRefusal;
use crate::state::AppState;
use anyhow::{Result, bail};
use std::fs;
use std::path::Path as FsPath;
use std::time::Duration;
pub(crate) enum EngramObservationSourceRefusal {
    #[cfg(test)]
    Legacy(SourceBasisRefusal),
    OwnerUnavailable,
}

// A shape check of an identity already in memory. It runs outside the calling
// capture's cancellation: a host shutdown that cancels the capture does not
// make a complete identity look malformed, and a malformed identity is never
// accepted. Its own budget deadline still bounds it.
pub(crate) fn engram_observation_identity_valid(
    revision: &str,
    source_id: Option<&EngramSourceId>,
) -> bool {
    match source_id {
        Some(source_id) => {
            revision.is_empty()
                && serde_json::to_vec(source_id)
                    .is_ok_and(|bytes| bytes.len() <= ENGRAM_SOURCE_JSON_LIMIT)
                && without_capture_cancellation(|| {
                    source_id.validate(std::time::Instant::now() + ENGRAM_SOURCE_COMMAND_BUDGET)
                })
                .is_ok()
        }
        None => false,
    }
}

// Receipt read-back keeps the predecessor's identity contract. This is not
// admission for a new send: outbound builders use the SourceId-only check.
pub(crate) fn engram_observation_stored_identity_valid(
    revision: &str,
    source_id: Option<&EngramSourceId>,
) -> bool {
    engram_observation_identity_valid(revision, source_id)
        || source_id.is_none()
            && !revision.trim().is_empty()
            && revision.trim() == revision
            && revision.len() <= 512
}

pub(crate) fn engram_observation_source_formats_match(
    before: Option<&EngramSourceId>,
    after: Option<&EngramSourceId>,
) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => before.same_format(after),
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn engram_observation_same_source(
    baseline: &EngramMeasuredBaseline,
    source: &EngramExecutionSourceBasis,
) -> bool {
    baseline.source_id == source.source_id && baseline.source_revision == source.source_revision
}

impl AppState {
    // Root/store/configuration are pinned before I/O and checked again after
    // it. The configured source command receives the admitted observation plan.
    // An unavailable owner supplies no sighting and no diagnostic payload.
    pub(crate) fn engram_observation_source_capture(
        &self,
        session: &str,
        place: &EngramBasisPlace,
        budget: Duration,
    ) -> Result<Option<EngramExecutionSourceBasis>, EngramObservationSourceRefusal> {
        #[cfg(test)]
        {
            let capture = self
                .inner
                .lock()
                .expect("state mutex poisoned")
                .test_engram_source_capture
                .clone();
            if let Some(capture) = capture {
                return capture(place, budget).map_err(EngramObservationSourceRefusal::Legacy);
            }
        }
        let deadline =
            EngramSourcePhasePlan::from(engram_source_now() + engram_operation_timeout(budget));
        let measured = || -> Result<EngramExecutionSourceBasis> {
            deadline.check()?;
            let scope = EngramRuntimeClosingScope::capture(
                &self.inner.lock().expect("state mutex poisoned"),
                session,
            )
            .map_err(anyhow::Error::msg)?;
            let root = match place {
                EngramBasisPlace::Workdir(workdir) => {
                    let workdir = FsPath::new(workdir);
                    if !fs::metadata(workdir).is_ok_and(|metadata| metadata.is_dir()) {
                        bail!("observation workdir is unavailable");
                    }
                    engram_worktree_root_path(workdir)
                }
                EngramBasisPlace::Named {
                    root,
                    common_dir_key,
                } => {
                    let path = FsPath::new(root);
                    let canonical = fs::canonicalize(path)?;
                    if engram_exact_path_key(&canonical) != engram_exact_path_key(path)
                        || engram_source_root_common_dir(path)
                            .as_ref()
                            .is_none_or(|common| engram_exact_path_key(common) != *common_dir_key)
                    {
                        bail!("observation root no longer names its original worktree");
                    }
                    canonical
                }
            };
            let cwd = engram_host_workdir(self.persistence_path.as_ref())?;
            #[cfg(test)]
            let scripted = self
                .inner
                .lock()
                .expect("state mutex poisoned")
                .test_observation_source_owner
                .clone();
            let (_, observation) = engram_source_owner_observe_with(
                &scope.connection.binary_path,
                &root,
                &cwd,
                deadline,
                |binary, cwd, args, until, limit| {
                    #[cfg(test)]
                    if let Some(run) = &scripted {
                        return run(binary, cwd, args, until, limit);
                    }
                    engram_source_owner_run(binary, cwd, args, until, limit)
                },
            )?;
            let source_id = observation.into_source_id(deadline.completion_deadline)?;
            scope
                .require_current(&self.inner.lock().expect("state mutex poisoned"), session)
                .map_err(|_| anyhow::anyhow!("observation authority changed during capture"))?;
            if let EngramBasisPlace::Named {
                root: named,
                common_dir_key,
            } = place
            {
                if fs::canonicalize(named)? != root
                    || engram_source_root_common_dir(FsPath::new(named))
                        .as_ref()
                        .is_none_or(|common| engram_exact_path_key(common) != *common_dir_key)
                {
                    bail!("observation root changed during capture");
                }
            }
            let workspace_id = fs::canonicalize(&root)?.to_string_lossy().into_owned();
            engram_observation_text(
                &workspace_id,
                ENGRAM_OBSERVATION_MAX_SOURCE_BYTES,
                "workspace_id",
            )
            .map_err(anyhow::Error::msg)?;
            engram_source_before_deadline(deadline.completion_deadline)?;
            Ok(EngramExecutionSourceBasis {
                workspace_id,
                source_revision: String::new(),
                source_id: Some(source_id),
                source_root_generation: None,
                source_root_state: None,
            })
        };
        measured()
            .map(Some)
            .map_err(|_| EngramObservationSourceRefusal::OwnerUnavailable)
    }
}
