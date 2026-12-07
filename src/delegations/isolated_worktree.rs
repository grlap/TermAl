// The isolated Git worktree of a writable delegation child: where it goes,
// creating it, carrying the parent's patch into it, and removing it when
// creation fails. Does not own the worktree's location rules
// (delegation_worktree_location.rs) or its owner record
// (delegation_worktree_owner.rs). New file, split from delegations.rs.

use crate::delegation_worker::prepare_committed_worker_worktree_with_common_dir;
use crate::delegation_worktree_location::{
    DELEGATION_WORKTREES_DIR, delegation_worktree_folder_name, ensure_isolated_worktree_ignored,
    isolated_worktree_relative_path, refuse_worktree_beyond_git_path_limit_with_common_dir,
};
use crate::delegation_worktree_owner::record_delegation_worktree_owner;
use crate::delegations::MAX_ISOLATED_WORKTREE_PATCH_BYTES;
use crate::delegations::create::validate_delegation_cwd_input;
use crate::git::{extract_git_command_error, git_command, resolve_git_repo_root_and_common_dir};
use crate::paths::{
    canonicalize_path_with_existing_ancestor, normalize_user_facing_path, resolve_requested_path,
};
use crate::wire::ApiError;
use anyhow::Result;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::{fs, io};

pub(crate) struct PreparedIsolatedWorktree {
    pub(crate) child_cwd: String,
    pub(crate) source_repo_root: String,
    pub(crate) worktree_root: String,
    pub(crate) base_revision: Option<String>,
}

pub(crate) struct IsolatedWorktreeCleanupGuard {
    pub(crate) armed: bool,
    pub(crate) source_repo_root: PathBuf,
    pub(crate) worktree_root: PathBuf,
}

impl IsolatedWorktreeCleanupGuard {
    pub(crate) fn new(source_repo_root: &FsPath, worktree_root: &FsPath) -> Self {
        Self {
            armed: true,
            source_repo_root: source_repo_root.to_path_buf(),
            worktree_root: worktree_root.to_path_buf(),
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for IsolatedWorktreeCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let _ = git_command()
            .arg("-C")
            .arg(&self.source_repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree_root)
            .output();
        let _ = fs::remove_dir_all(&self.worktree_root);
    }
}

pub(crate) fn prepare_isolated_delegation_worktree(
    source_cwd: &str,
    requested_worktree_path: Option<&str>,
    delegation_id: &str,
    worker_base: Option<&str>,
) -> Result<PreparedIsolatedWorktree, ApiError> {
    if let Some(path) = requested_worktree_path {
        validate_delegation_cwd_input(path)?;
    }
    let source_cwd_path = fs::canonicalize(FsPath::new(source_cwd))
        .map(|path| normalize_user_facing_path(&path))
        .map_err(|err| {
            ApiError::bad_request(format!(
                "delegation cwd `{source_cwd}` could not be resolved: {err}"
            ))
        })?;
    let (source_repo_root, source_common_dir) =
        resolve_git_repo_root_and_common_dir(&source_cwd_path)?.ok_or_else(|| {
            ApiError::bad_request("isolatedWorktree delegation requires a git repository")
        })?;
    let source_repo_root = fs::canonicalize(&source_repo_root)
        .map(|path| normalize_user_facing_path(&path))
        .map_err(|err| {
            ApiError::internal(format!(
                "failed to canonicalize git repo root {}: {err}",
                source_repo_root.display()
            ))
        })?;
    let relative_cwd = source_cwd_path
        .strip_prefix(&source_repo_root)
        .map_err(|_| {
            ApiError::bad_request(format!(
                "delegation cwd `{}` must stay inside git repository `{}`",
                source_cwd_path.display(),
                source_repo_root.display()
            ))
        })?
        .to_path_buf();

    let worktree_root =
        resolve_isolated_worktree_root(requested_worktree_path, &source_repo_root, delegation_id)?;

    ensure_isolated_worktree_target_available(&worktree_root)?;
    if let Some(base) = worker_base {
        let prepared = prepare_committed_worker_worktree_with_common_dir(
            &source_repo_root,
            source_common_dir.as_deref(),
            &worktree_root,
            &relative_cwd,
            base,
        )?;
        let mut cleanup_guard =
            IsolatedWorktreeCleanupGuard::new(&source_repo_root, &worktree_root);
        record_delegation_worktree_owner(&worktree_root, delegation_id)?;
        cleanup_guard.disarm();
        return Ok(prepared);
    }
    let staged_patch = git_repo_output(
        &source_repo_root,
        &["diff", "--cached", "--binary"],
        "failed to collect staged git diff for isolated worktree",
    )?;
    let unstaged_patch = git_repo_output(
        &source_repo_root,
        &["diff", "--binary"],
        "failed to collect unstaged git diff for isolated worktree",
    )?;
    let untracked_files = git_repo_output(
        &source_repo_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        "failed to collect untracked files for isolated worktree",
    )?;
    validate_isolated_worktree_no_untracked_files(&untracked_files)?;
    validate_isolated_worktree_patch_size(&staged_patch, &unstaged_patch)?;

    create_detached_git_worktree_with_common_dir(
        &source_repo_root,
        source_common_dir.as_deref(),
        &worktree_root,
        "HEAD",
    )?;
    let mut cleanup_guard = IsolatedWorktreeCleanupGuard::new(&source_repo_root, &worktree_root);
    record_delegation_worktree_owner(&worktree_root, delegation_id)?;
    if git_patch_has_content(&staged_patch) {
        run_git_repo_command_with_input(
            &worktree_root,
            &["apply", "--index", "--binary"],
            &staged_patch,
            "failed to apply staged git diff to isolated worktree",
        )?;
    }
    if git_patch_has_content(&unstaged_patch) {
        run_git_repo_command_with_input(
            &worktree_root,
            &["apply", "--binary"],
            &unstaged_patch,
            "failed to apply unstaged git diff to isolated worktree",
        )?;
    }

    cleanup_guard.disarm();
    let child_cwd = normalize_user_facing_path(&worktree_root.join(relative_cwd));
    Ok(PreparedIsolatedWorktree {
        child_cwd: child_cwd.to_string_lossy().into_owned(),
        source_repo_root: source_repo_root.to_string_lossy().into_owned(),
        worktree_root: worktree_root.to_string_lossy().into_owned(),
        base_revision: None,
    })
}

/// Where an isolated delegation's worktree goes: by default
/// `<source repo>/.worktrees/d-<first twelve hex digits of the id>`, otherwise
/// the requested path. Either way it lies strictly inside the source
/// repository, outside its `.git`, in a directory Git ignores, so the parent's
/// status and dirty-state capture never see it
/// (delegation_worktree_location.rs).
fn resolve_isolated_worktree_root(
    path: Option<&str>,
    source_repo_root: &FsPath,
    delegation_id: &str,
) -> Result<PathBuf, ApiError> {
    let requested_path = match path.map(str::trim).filter(|value| !value.is_empty()) {
        Some(path) => resolve_requested_path(path)?,
        None => source_repo_root
            .join(DELEGATION_WORKTREES_DIR)
            .join(delegation_worktree_folder_name(delegation_id)),
    };
    let worktree_root = canonicalize_path_with_existing_ancestor(&requested_path)?;
    let relative = isolated_worktree_relative_path(source_repo_root, &worktree_root)?;
    ensure_isolated_worktree_ignored(source_repo_root, &relative)?;
    Ok(worktree_root)
}

fn ensure_isolated_worktree_target_available(worktree_root: &FsPath) -> Result<(), ApiError> {
    match fs::metadata(worktree_root) {
        Ok(metadata) if !metadata.is_dir() => Err(ApiError::bad_request(format!(
            "isolated worktree path `{}` must be a directory",
            worktree_root.display()
        ))),
        Ok(_) => {
            let mut entries = fs::read_dir(worktree_root).map_err(|err| {
                ApiError::internal(format!(
                    "failed to inspect isolated worktree path {}: {err}",
                    worktree_root.display()
                ))
            })?;
            if entries.next().is_some() {
                return Err(ApiError::bad_request(format!(
                    "isolated worktree path `{}` must be empty or not exist",
                    worktree_root.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ApiError::internal(format!(
            "failed to inspect isolated worktree path {}: {err}",
            worktree_root.display()
        ))),
    }
}

#[cfg(test)]
pub(crate) fn create_detached_git_worktree(
    source_repo_root: &FsPath,
    worktree_root: &FsPath,
    revision: &str,
) -> Result<(), ApiError> {
    create_detached_git_worktree_with_common_dir(source_repo_root, None, worktree_root, revision)
}

pub(crate) fn create_detached_git_worktree_with_common_dir(
    source_repo_root: &FsPath,
    common_dir: Option<&str>,
    worktree_root: &FsPath,
    revision: &str,
) -> Result<(), ApiError> {
    refuse_worktree_beyond_git_path_limit_with_common_dir(
        source_repo_root,
        worktree_root,
        common_dir,
    )?;
    let parent = worktree_root.parent().ok_or_else(|| {
        ApiError::bad_request(format!(
            "isolated worktree path `{}` is invalid",
            worktree_root.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|err| {
        ApiError::internal(format!(
            "failed to create isolated worktree parent {}: {err}",
            parent.display()
        ))
    })?;

    let output = git_command()
        .arg("-C")
        .arg(source_repo_root)
        .args(["worktree", "add", "--detach", "--"])
        .arg(worktree_root)
        .arg(revision)
        .output()
        .map_err(|err| ApiError::internal(format!("failed to create git worktree: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = extract_git_command_error(&output);
    if detail.is_empty() {
        Err(ApiError::bad_request(
            "failed to create isolated git worktree",
        ))
    } else {
        Err(ApiError::bad_request(format!(
            "failed to create isolated git worktree: {detail}"
        )))
    }
}

pub(crate) fn git_repo_output(
    repo_root: &FsPath,
    args: &[&str],
    error_context: &str,
) -> Result<Vec<u8>, ApiError> {
    let output = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let detail = extract_git_command_error(&output);
    if detail.is_empty() {
        Err(ApiError::bad_request(error_context))
    } else {
        Err(ApiError::bad_request(format!("{error_context}: {detail}")))
    }
}

fn run_git_repo_command_with_input(
    repo_root: &FsPath,
    args: &[&str],
    input: &[u8],
    error_context: &str,
) -> Result<(), ApiError> {
    let mut child = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    let Some(mut stdin) = child.stdin.take() else {
        return Err(ApiError::internal(format!(
            "{error_context}: failed to open git stdin"
        )));
    };
    stdin
        .write_all(input)
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    drop(stdin);

    let output = child
        .wait_with_output()
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = extract_git_command_error(&output);
    if detail.is_empty() {
        Err(ApiError::bad_request(error_context))
    } else {
        Err(ApiError::bad_request(format!("{error_context}: {detail}")))
    }
}

fn git_patch_has_content(patch: &[u8]) -> bool {
    patch.iter().any(|byte| !byte.is_ascii_whitespace())
}

fn validate_isolated_worktree_patch_size(
    staged_patch: &[u8],
    unstaged_patch: &[u8],
) -> Result<(), ApiError> {
    validate_isolated_worktree_patch_size_bytes(staged_patch.len(), unstaged_patch.len())
}

pub(crate) fn validate_isolated_worktree_patch_size_bytes(
    staged_patch_bytes: usize,
    unstaged_patch_bytes: usize,
) -> Result<(), ApiError> {
    let total = staged_patch_bytes
        .checked_add(unstaged_patch_bytes)
        .ok_or_else(|| {
            ApiError::bad_request(format!(
                "isolated worktree dirty-state patch is too large; limit is {MAX_ISOLATED_WORKTREE_PATCH_BYTES} bytes"
            ))
        })?;
    if total > MAX_ISOLATED_WORKTREE_PATCH_BYTES {
        return Err(ApiError::bad_request(format!(
            "isolated worktree dirty-state patch is {total} bytes; limit is {MAX_ISOLATED_WORKTREE_PATCH_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_isolated_worktree_no_untracked_files(untracked_files: &[u8]) -> Result<(), ApiError> {
    let mut paths = untracked_files
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }

    paths.sort();
    let mut listed_paths = paths.iter().take(5).cloned().collect::<Vec<_>>();
    if paths.len() > listed_paths.len() {
        listed_paths.push(format!("and {} more", paths.len() - listed_paths.len()));
    }
    Err(ApiError::bad_request(format!(
        "isolatedWorktree delegation cannot materialize untracked files yet; stage, stash, or remove untracked file(s): {}",
        listed_paths.join(", ")
    )))
}
