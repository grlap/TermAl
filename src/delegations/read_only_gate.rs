// The gate of a read-only delegation child: which write actions and
// approvals it refuses, the write scope a session is checked against, and
// the control-plane calls a child is still allowed (submitting a review
// result or an acceptance evaluation, reading acceptance evidence).
// Owns: the `ensure_read_only_delegation_allows_*` checks, the scope
// matching and `delegation_control_plane_capability_allowed`. Does not own
// the agents' own permission rules. New file, split from delegations.rs.

use crate::acceptance::acceptance_evaluation_submit_authority_locked;
use crate::delegation_mcp::DelegationControlPlaneCapability;
use crate::delegations::delegation_git_boundary;
use crate::delegations::lifecycle::delegation_is_terminal;
use crate::paths::{normalize_optional_identifier, normalize_path_best_effort, path_contains};
use crate::state::{AppState, StateInner};
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{
    AcceptanceEvaluationSubmission, ApiError, DelegationMode, DelegationStatus,
    DelegationWritePolicy,
};
use anyhow::Result;
use axum::http::StatusCode;
use std::fs;
use std::path::{Path as FsPath, PathBuf};

impl AppState {
    pub(crate) fn ensure_read_only_delegation_allows_write_action(
        &self,
        session_id: Option<&str>,
        project_id: Option<&str>,
        workdir: Option<&str>,
        action: &str,
    ) -> Result<(), ApiError> {
        self.ensure_read_only_delegation_allows_scoped_action(
            session_id,
            project_id,
            workdir,
            action,
            DelegationWriteScopeMode::Project,
        )
    }

    pub(crate) fn ensure_read_only_delegation_allows_approval(
        &self,
        session_id: &str,
    ) -> Result<(), ApiError> {
        self.ensure_read_only_delegation_allows_scoped_action(
            Some(session_id),
            None,
            None,
            "approval acceptance",
            DelegationWriteScopeMode::Approval,
        )
    }

    fn ensure_read_only_delegation_allows_scoped_action(
        &self,
        session_id: Option<&str>,
        project_id: Option<&str>,
        workdir: Option<&str>,
        action: &str,
        scope_mode: DelegationWriteScopeMode,
    ) -> Result<(), ApiError> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()?;
        let session_id = normalize_optional_identifier(session_id);
        let project_id = normalize_optional_identifier(project_id);
        let workdir = workdir.map(str::trim).filter(|value| !value.is_empty());
        if session_id.is_none() && project_id.is_none() && workdir.is_none() {
            return Ok(());
        }
        let (
            blocked_by_session_delegation,
            mut write_targets,
            delegated_write_scopes,
            local_projects,
        ) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let blocked_by_session_delegation =
                read_only_session_delegation_block_locked(&inner, session_id);
            if blocked_by_session_delegation.is_some() {
                (
                    blocked_by_session_delegation,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                // Missing/non-visible sessions do not short-circuit here: explicit
                // project/workdir scope may still overlap a running delegation.
                let session_record = session_id
                    .and_then(|session_id| inner.find_visible_session_index(session_id))
                    .and_then(|session_index| inner.sessions.get(session_index));

                let mut write_targets = Vec::new();
                if project_id.is_some() || workdir.is_some() {
                    write_targets.push(DelegationWriteTarget {
                        project_id: project_id.map(str::to_owned),
                        workdir: workdir.map(str::to_owned),
                    });
                }
                if let Some(record) = session_record {
                    let session_workdir = record.session.workdir.trim();
                    write_targets.push(DelegationWriteTarget {
                        project_id: record.session.project_id.clone(),
                        workdir: if session_workdir.is_empty() {
                            None
                        } else {
                            Some(session_workdir.to_owned())
                        },
                    });
                }

                let delegated_write_scopes = if write_targets
                    .iter()
                    .any(|target| target.project_id.is_some() || target.workdir.is_some())
                {
                    inner
                        .running_read_only_delegations
                        .iter()
                        .filter_map(|delegation_index| inner.delegations.get(*delegation_index))
                        .filter_map(|delegation| {
                            let session_scope = inner
                                .find_session_index(&delegation.child_session_id)
                                .and_then(|index| inner.sessions.get(index));
                            let (project_id, workdir) = session_scope
                                .map(|record| {
                                    (
                                        record.session.project_id.clone(),
                                        record.session.workdir.trim().to_owned(),
                                    )
                                })
                                .unwrap_or_else(|| (None, delegation.cwd.trim().to_owned()));
                            Some(DelegationWriteScope {
                                title: delegation.title.clone(),
                                project_id,
                                workdir,
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let needs_local_project_inference =
                    matches!(scope_mode, DelegationWriteScopeMode::Project)
                        && write_targets.iter().any(|target| {
                            target.workdir.is_some()
                                || (target.project_id.is_some() && target.workdir.is_none())
                        });
                let local_projects: Vec<LocalProjectWriteScope> = if needs_local_project_inference {
                    inner
                        .projects
                        .iter()
                        .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
                        .filter_map(|project| {
                            let root_path = project.root_path.trim();
                            (!root_path.is_empty()).then(|| LocalProjectWriteScope {
                                project_id: project.id.clone(),
                                root_path: root_path.to_owned(),
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (
                    blocked_by_session_delegation,
                    write_targets,
                    delegated_write_scopes,
                    local_projects,
                )
            }
        };
        append_local_project_write_targets(&mut write_targets, &local_projects);
        let blocked_by_scope_delegation = delegated_write_scopes.iter().find(|scope| {
            write_targets.iter().any(|target| match scope_mode {
                DelegationWriteScopeMode::Project => delegation_write_scope_matches(
                    scope,
                    target.project_id.as_deref(),
                    target.workdir.as_deref(),
                ),
                DelegationWriteScopeMode::Approval => {
                    delegation_approval_scope_matches(scope, target.workdir.as_deref())
                }
            })
        });
        if blocked_by_session_delegation.is_some() || blocked_by_scope_delegation.is_some() {
            let delegation_title = blocked_by_session_delegation
                .and_then(|block| block.title)
                .or_else(|| blocked_by_scope_delegation.map(|scope| scope.title.clone()));
            let detail = delegation_title
                .map(|title| format!(" while read-only delegation `{title}` is running"))
                .unwrap_or_else(|| {
                    " while an expired read-only delegation is still attached".to_owned()
                });
            return Err(ApiError::from_status(
                StatusCode::FORBIDDEN,
                format!("{action} is disabled for read-only delegated sessions{detail}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn ensure_read_only_delegation_allows_session_write_action(
        &self,
        session_id: Option<&str>,
        action: &str,
    ) -> Result<(), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner.require_delegation_inventory()?;
        if let Some(block) = read_only_session_delegation_block_locked(&inner, session_id) {
            let detail = block
                .title
                .map(|title| format!(" while read-only delegation `{title}` is running"))
                .unwrap_or_else(|| {
                    " while an expired read-only delegation is still attached".to_owned()
                });
            return Err(ApiError::from_status(
                StatusCode::FORBIDDEN,
                format!("{action} is disabled for read-only delegated sessions{detail}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn delegation_control_plane_capability_allowed(
        &self,
        child_session_id: &str,
        capability: DelegationControlPlaneCapability,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        delegation_control_plane_capability_allowed_locked(&inner, child_session_id, capability)
    }
}

/// `delegation_control_plane_capability_allowed` for a caller that already
/// holds the state lock.
pub(crate) fn delegation_control_plane_capability_allowed_locked(
    inner: &StateInner,
    child_session_id: &str,
    capability: DelegationControlPlaneCapability,
) -> bool {
    let Some(delegation_index) = inner.find_delegation_index_by_child_session_id(child_session_id)
    else {
        return false;
    };
    let delegation = &inner.delegations[delegation_index];
    match capability {
        DelegationControlPlaneCapability::SubmitAcceptanceEvaluation => {
            acceptance_evaluation_submit_authority_locked(inner, child_session_id).is_ok()
        }
        DelegationControlPlaneCapability::ReadAcceptanceEvidence => {
            acceptance_evaluation_submit_authority_locked(inner, child_session_id).is_ok_and(|a| {
                matches!(a.target.submission, AcceptanceEvaluationSubmission::None)
                    && a.target
                        .attempt_history
                        .as_ref()
                        .is_some_and(|h| h.evidence_recovery_enabled)
            })
        }
        DelegationControlPlaneCapability::SubmitReviewResult => {
            delegation.child_session_id == child_session_id
                && delegation.mode == DelegationMode::Reviewer
                && delegation.status == DelegationStatus::Running
                && inner
                    .find_session_index(child_session_id)
                    .and_then(|index| inner.sessions.get(index))
                    .is_some_and(|child| {
                        !child.hidden
                            && child.is_local_session()
                            && child.session.parent_delegation_id.as_deref()
                                == Some(delegation.id.as_str())
                    })
        }
    }
}

pub(crate) struct DelegationWriteScope {
    pub(crate) title: String,
    pub(crate) project_id: Option<String>,
    pub(crate) workdir: String,
}

#[derive(Clone, Copy)]
enum DelegationWriteScopeMode {
    Project,
    Approval,
}

struct DelegationWriteTarget {
    project_id: Option<String>,
    workdir: Option<String>,
}

struct LocalProjectWriteScope {
    project_id: String,
    root_path: String,
}

pub(crate) struct DelegationWriteBlock {
    pub(crate) title: Option<String>,
}

fn append_local_project_write_targets(
    write_targets: &mut Vec<DelegationWriteTarget>,
    local_projects: &[LocalProjectWriteScope],
) {
    let mut inferred_targets = Vec::new();
    for target in write_targets.iter() {
        if let Some(project_id) = target.project_id.as_deref() {
            if let Some(project) = local_projects
                .iter()
                .find(|project| project.project_id == project_id)
            {
                inferred_targets.push(DelegationWriteTarget {
                    project_id: Some(project.project_id.clone()),
                    workdir: Some(project.root_path.clone()),
                });
            }
        }

        let Some(workdir) = target.workdir.as_deref() else {
            continue;
        };
        // A workdir in a Git tree of its own nested in the project, such as an
        // isolated delegation worktree under `.worktrees/`, is not the project.
        for project in local_projects.iter().filter(|project| {
            path_contains(&project.root_path, FsPath::new(workdir))
                && !nested_independent_git_tree(
                    FsPath::new(&project.root_path),
                    FsPath::new(workdir),
                )
        }) {
            inferred_targets.push(DelegationWriteTarget {
                project_id: Some(project.project_id.clone()),
                workdir: Some(project.root_path.clone()),
            });
        }
    }
    write_targets.extend(inferred_targets);
}

pub(crate) fn read_only_session_delegation_block_locked(
    inner: &StateInner,
    session_id: Option<&str>,
) -> Option<DelegationWriteBlock> {
    let session_id = normalize_optional_identifier(session_id)?;
    let session_index = inner.find_visible_session_index(session_id)?;
    let record = inner.sessions.get(session_index)?;
    let delegation_id = record.session.parent_delegation_id.as_deref()?;
    match inner
        .delegations
        .iter()
        .find(|delegation| delegation.id == delegation_id)
    {
        Some(delegation)
            if !delegation_is_terminal(delegation.status)
                && delegation.write_policy == DelegationWritePolicy::ReadOnly =>
        {
            Some(DelegationWriteBlock {
                title: Some(delegation.title.clone()),
            })
        }
        Some(_) => None,
        None => {
            // Production paths should not leave a child session pointing at a
            // missing delegation. If that anomaly appears, keep writes blocked
            // and use fallback wording so the stale link is visible.
            Some(DelegationWriteBlock { title: None })
        }
    }
}

pub(crate) fn delegation_write_scope_matches(
    scope: &DelegationWriteScope,
    project_id: Option<&str>,
    workdir: Option<&str>,
) -> bool {
    if project_id.is_some_and(|project_id| scope.project_id.as_deref() == Some(project_id)) {
        return true;
    }
    let scope_workdir = scope.workdir.trim();
    if scope_workdir.is_empty() {
        return false;
    }
    workdir.is_some_and(|workdir| {
        // Match both directions: callers writing inside the delegated tree and
        // callers targeting a broader ancestor of the delegated tree are blocked.
        // A Git tree of its own nested in the delegated tree is not part of it.
        (path_contains(scope_workdir, FsPath::new(workdir))
            && !nested_independent_git_tree(FsPath::new(scope_workdir), FsPath::new(workdir)))
            || path_contains(workdir, FsPath::new(scope_workdir))
    })
}

/// Whether `inner` lies in a Git tree of its own nested under `outer`, such as
/// an isolated delegation worktree in the repository's `.worktrees/`: the
/// nearest directory from `inner` up to, but not including, `outer` that holds
/// a `.git` marker is a valid Git boundary. Files there are not part of
/// `outer`'s tree. Anything that cannot be confirmed counts as part of it.
/// Inspects the filesystem, so callers hold no state lock.
fn nested_independent_git_tree(outer: &FsPath, inner: &FsPath) -> bool {
    let outer = normalize_path_best_effort(outer);
    let inner = normalize_path_best_effort(inner);
    if inner == outer || !inner.starts_with(&outer) {
        return false;
    }
    for directory in inner
        .ancestors()
        .take_while(|path| *path != outer.as_path())
    {
        // Only a directory holds a Git marker: a file target, or a path not
        // created yet, is judged by the directories that contain it.
        if !directory.is_dir() {
            continue;
        }
        match fs::metadata(directory.join(".git")) {
            // Only a linked worktree is a tree of its own. A submodule or a
            // nested repository is part of the tree that contains it.
            Ok(metadata) if metadata.is_file() => {
                return delegation_git_boundary::is_valid(directory, false).unwrap_or(false)
                    && linked_worktree_git_dir(directory)
                        .is_some_and(|git_dir| git_dir.join("commondir").is_file());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return false,
        }
    }
    false
}

/// The Git directory a `.git` file in `directory` names.
fn linked_worktree_git_dir(directory: &FsPath) -> Option<PathBuf> {
    let text = fs::read_to_string(directory.join(".git")).ok()?;
    let path = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    Some(directory.join(path))
}

fn delegation_approval_scope_matches(scope: &DelegationWriteScope, workdir: Option<&str>) -> bool {
    let scope_workdir = scope.workdir.trim();
    let Some(workdir) = workdir.filter(|_| !scope_workdir.is_empty()) else {
        return false;
    };
    let reviewed = normalize_path_best_effort(FsPath::new(scope_workdir));
    let target = normalize_path_best_effort(FsPath::new(workdir));
    if target.starts_with(&reviewed) {
        // A Git tree of its own nested in the reviewed one, such as an
        // isolated delegation worktree, is not under review.
        return !nested_independent_git_tree(&reviewed, &target);
    }
    if !reviewed.starts_with(&target) {
        return false;
    }

    // Reviews often live in independent worktrees nested under the main checkout.
    // Their Git boundary does not freeze approvals in the containing checkout.
    // This filesystem inspection happens after the state snapshot lock is released.
    for directory in reviewed
        .ancestors()
        .take_while(|path| *path != target.as_path())
    {
        match fs::metadata(directory.join(".git")) {
            Ok(metadata) if metadata.is_file() || metadata.is_dir() => {
                return match delegation_git_boundary::is_valid(directory, metadata.is_dir()) {
                    Ok(valid) => !valid,
                    Err(err) => {
                        eprintln!("delegation approval Git boundary validation failed: {err}");
                        true
                    }
                };
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            // An unreadable or unusual marker cannot establish an independent tree.
            Err(err) => {
                eprintln!("delegation approval Git boundary inspection failed: {err}");
                return true;
            }
            Ok(_) => return true,
        }
    }
    true
}

pub(crate) fn delegated_child_dispatch_is_blocked_locked(
    inner: &StateInner,
    session_index: usize,
) -> bool {
    let Some(record) = inner.sessions.get(session_index) else {
        return false;
    };
    let Some(delegation_id) = record.session.parent_delegation_id.as_deref() else {
        return false;
    };
    inner
        .delegations
        .iter()
        .find(|delegation| {
            delegation.id == delegation_id && delegation.child_session_id == record.session.id
        })
        .is_some_and(|delegation| delegation_is_terminal(delegation.status))
}
