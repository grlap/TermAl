// Git operations — diff loading, status parsing, document readers,
// commit/push/sync orchestration, and worktree/index I/O.
//
// These are the helpers behind the `/api/git/...` endpoints; the HTTP
// handlers (`read_git_status`, `read_git_diff`, `apply_git_file_action`,
// `commit_git_changes`, `push_git_changes`, `sync_git_changes`) stay in
// api.rs, along with the low-level status-code parsing in the 7000s block.
//
// Extracted from api.rs into its own module so HTTP handler
// code and git-command plumbing live in separate files.

use crate::MAX_FILE_CONTENT_BYTES;
use crate::api_sse::stable_text_hash;
use crate::host_command::Command;
#[cfg(test)]
use crate::test_temp_paths::test_temp_dir;
#[cfg(all(windows, test))]
use crate::test_temp_root::TestTempRoot;
use crate::turns::infer_language_from_path;
use crate::wire::{ApiError, ApiErrorKind};
use crate::wire_git::{
    GitDiffChangeType, GitDiffDocumentContent, GitDiffDocumentSide, GitDiffDocumentSideSource,
    GitDiffRequest, GitDiffResponse, GitDiffSection, GitRepoActionResponse, GitStatusResponse,
};
use anyhow::Result;
use axum::http::StatusCode;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;

/// Loads Git diff for request.
pub(crate) fn load_git_diff_for_request(
    workdir: &FsPath,
    request: &GitDiffRequest,
) -> Result<GitDiffResponse, ApiError> {
    load_git_diff_for_request_with_document_loader(workdir, request, load_git_diff_document_content)
}

pub(crate) fn load_git_diff_for_request_with_document_loader<F>(
    workdir: &FsPath,
    request: &GitDiffRequest,
    load_document_content: F,
) -> Result<GitDiffResponse, ApiError>
where
    F: Fn(
        &FsPath,
        &str,
        Option<&str>,
        Option<&str>,
        GitDiffSection,
    ) -> Result<GitDiffDocumentContent, ApiError>,
{
    let workdir = normalize_git_workdir_path(workdir)?;
    let Some(repo_root) = resolve_git_repo_root(&workdir)? else {
        return Err(ApiError::bad_request("no git repository found"));
    };

    let current_path = normalize_git_repo_relative_path(&request.path)?;
    let original_path = request
        .original_path
        .as_deref()
        .map(normalize_git_repo_relative_path)
        .transpose()?;
    let status_code = request
        .status_code
        .as_deref()
        .and_then(|value| value.chars().next())
        .and_then(normalize_git_status_code);
    let is_submodule =
        if git_diff_request_requires_submodule_probe(request.section_id, status_code.as_deref()) {
            git_diff_path_is_submodule(
                &repo_root,
                &current_path,
                original_path.as_deref(),
                request.section_id,
            )?
        } else {
            false
        };
    let diff = load_git_file_diff_text(
        &repo_root,
        &current_path,
        original_path.as_deref(),
        status_code.as_deref(),
        request.section_id,
        is_submodule,
    )?;

    if diff.trim().is_empty() {
        return Err(ApiError::bad_request(explain_empty_git_diff(
            &repo_root,
            &current_path,
            original_path.as_deref(),
            request.section_id,
        )));
    }

    let file_path = repo_root.join(&current_path);
    let diff_identity = [
        repo_root.to_string_lossy().as_ref(),
        request.section_id.as_key(),
        current_path.as_str(),
        original_path.as_deref().unwrap_or(""),
        diff.as_str(),
    ]
    .join("\n");

    let diff_hash = stable_text_hash(&diff_identity);
    // `git-submodule` is a UI discriminator rather than a Monaco language.
    // It keeps the directory-backed path read-only and defaults the preview to
    // the raw nested patch, where per-file headers remain visible.
    let language = if is_submodule {
        Some("git-submodule".to_owned())
    } else {
        infer_language_from_path(FsPath::new(&current_path)).map(str::to_owned)
    };
    let mut document_enrichment_note = None;
    let document_content = if language.as_deref() == Some("markdown") {
        match load_document_content(
            &repo_root,
            &current_path,
            original_path.as_deref(),
            status_code.as_deref(),
            request.section_id,
        ) {
            Ok(content) => Some(content),
            Err(error) if should_degrade_git_diff_document_enrichment_error(&error) => {
                document_enrichment_note = git_diff_document_enrichment_note(&error);
                eprintln!(
                    "backend warning> git diff Markdown enrichment skipped for {}: {}",
                    current_path, error.message
                );
                None
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };

    Ok(GitDiffResponse {
        change_type: if matches!(status_code.as_deref(), Some("A" | "?")) {
            GitDiffChangeType::Create
        } else {
            GitDiffChangeType::Edit
        },
        change_set_id: format!("git-diff-{diff_hash}"),
        diff,
        diff_id: format!("git:{diff_hash}"),
        file_path: file_path
            .exists()
            .then(|| file_path.to_string_lossy().into_owned()),
        language,
        document_enrichment_note,
        document_content,
        summary: if is_submodule {
            format!(
                "{} submodule changes in {}",
                request.section_id.summary_label(),
                current_path
            )
        } else {
            format!(
                "{} changes in {}",
                request.section_id.summary_label(),
                current_path
            )
        },
    })
}

#[path = "git_status.rs"]
mod git_status;
pub(crate) use git_status::*;

/// Normalizes Git working directory path.
pub(crate) fn normalize_git_workdir_path(path: &FsPath) -> Result<PathBuf, ApiError> {
    if path.is_dir() {
        return Ok(path.to_path_buf());
    }

    path.parent()
        .map(FsPath::to_path_buf)
        .ok_or_else(|| ApiError::bad_request("cannot inspect git status for a root file path"))
}

/// Normalizes Git repo relative path.
pub(crate) fn normalize_git_repo_relative_path(path: &str) -> Result<String, ApiError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("git file path cannot be empty"));
    }

    let is_rooted_or_prefixed = FsPath::new(trimmed).components().any(|component| {
        matches!(
            component,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        )
    });
    // `\foo` is a rooted Windows path. On Unix hosts `Path::components`
    // treats it as a normal component, so keep this explicit API-level guard.
    if is_rooted_or_prefixed || trimmed.starts_with('\\') {
        return Err(ApiError::bad_request(
            "git file actions require repository-relative paths",
        ));
    }

    if trimmed.contains('\0') {
        return Err(ApiError::bad_request(
            "git file path contains invalid characters",
        ));
    }

    if trimmed
        .split(['/', '\\'])
        .any(|component| component == "..")
    {
        return Err(ApiError::bad_request(
            "git file path cannot contain parent-directory traversal",
        ));
    }

    Ok(trimmed.to_owned())
}

/// Collects Git pathspecs.
pub(crate) fn collect_git_pathspecs(
    current_path: &str,
    original_path: Option<&str>,
) -> Vec<String> {
    let mut pathspecs = Vec::new();
    if let Some(original_path) = original_path.filter(|original| *original != current_path) {
        pathspecs.push(original_path.to_owned());
    }
    pathspecs.push(current_path.to_owned());
    pathspecs
}

/// Collects pathspecs for staging a Git file action.
pub(crate) fn collect_git_stage_pathspecs(
    current_path: &str,
    original_path: Option<&str>,
    status_code: Option<&str>,
) -> Vec<String> {
    match status_code.and_then(|code| code.trim().chars().next()) {
        Some('C' | 'R') => collect_git_pathspecs(current_path, original_path),
        _ => vec![current_path.to_owned()],
    }
}

/// Loads Git file diff text.
fn load_git_file_diff_text(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    status_code: Option<&str>,
    section_id: GitDiffSection,
    is_submodule: bool,
) -> Result<String, ApiError> {
    if matches!(section_id, GitDiffSection::Unstaged) && status_code == Some("?") {
        return build_untracked_git_diff(repo_root, current_path);
    }

    let pathspecs = collect_git_pathspecs(current_path, original_path);
    let mut command = git_literal_pathspec_command();
    command
        .arg("-C")
        .arg(repo_root)
        .arg("diff")
        .arg("--find-renames");

    if matches!(section_id, GitDiffSection::Staged) {
        command.arg("--cached");
    }
    if is_submodule {
        command
            .arg("--ignore-submodules=none")
            .arg("--submodule=diff");
    }

    let output = command
        .arg("--")
        .args(&pathspecs)
        .output()
        .map_err(|err| ApiError::internal(format!("failed to load git diff: {err}")))?;

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr.is_empty() {
        Err(ApiError::internal("failed to load git diff"))
    } else {
        Err(ApiError::internal(format!(
            "failed to load git diff: {stderr}"
        )))
    }
}

/// Explains an empty successful `git diff` without collapsing every cause
/// into the same opaque error. A fresh status check is intentionally first:
/// stale UI entries are the common case when another process commits while
/// the Git panel is open.
fn explain_empty_git_diff(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    section_id: GitDiffSection,
) -> String {
    finalize_empty_git_diff_explanation(
        current_path,
        section_id,
        inspect_empty_git_diff(repo_root, current_path, original_path, section_id),
    )
}

pub(crate) fn finalize_empty_git_diff_explanation(
    current_path: &str,
    section_id: GitDiffSection,
    inspection: Result<String, ApiError>,
) -> String {
    inspection.unwrap_or_else(|err| {
        eprintln!(
            "git> auxiliary empty-diff inspection failed for `{current_path}`: {}",
            err.message
        );
        empty_git_diff_reason(current_path, section_id, false, true, "", "")
    })
}

fn inspect_empty_git_diff(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    section_id: GitDiffSection,
) -> Result<String, ApiError> {
    let status = load_git_status_for_repo_root(repo_root, Some(repo_root), false)?;
    let selected_change_still_exists = status.files.iter().any(|file| {
        let matches_path = file.path == current_path
            || file.original_path.as_deref() == Some(current_path)
            || original_path.is_some_and(|original| {
                file.path == original || file.original_path.as_deref() == Some(original)
            });
        let matches_section = match section_id {
            GitDiffSection::Staged => file.index_status.is_some(),
            GitDiffSection::Unstaged => file.worktree_status.is_some(),
        };
        matches_path && matches_section
    });

    if !selected_change_still_exists {
        return Ok(empty_git_diff_reason(
            current_path,
            section_id,
            status.is_clean,
            false,
            "",
            "",
        ));
    }

    let (summary, numstat) =
        load_git_file_diff_summary_and_numstat(repo_root, current_path, original_path, section_id)?;

    Ok(empty_git_diff_reason(
        current_path,
        section_id,
        status.is_clean,
        true,
        &summary,
        &numstat,
    ))
}

pub(crate) fn empty_git_diff_reason(
    current_path: &str,
    section_id: GitDiffSection,
    status_is_clean: bool,
    selected_change_still_exists: bool,
    summary: &str,
    numstat: &str,
) -> String {
    if !selected_change_still_exists {
        if status_is_clean {
            return format!(
                "`{current_path}` now matches HEAD. Refresh Git status to remove the stale entry."
            );
        }
        if matches!(section_id, GitDiffSection::Staged) {
            return format!(
                "The staged version of `{current_path}` no longer differs from HEAD. Refresh Git status to remove the stale entry."
            );
        }
        return format!(
            "The unstaged version of `{current_path}` no longer differs from the index. Refresh Git status to remove the stale entry."
        );
    }

    if summary
        .lines()
        .any(|line| line.to_ascii_lowercase().contains("mode change"))
    {
        return format!(
            "Only file mode metadata changed for `{current_path}`; there is no textual diff to display."
        );
    }

    if numstat.lines().any(|line| {
        let mut fields = line.split('\t');
        fields.next() == Some("-") && fields.next() == Some("-")
    }) {
        return format!(
            "`{current_path}` is a binary change; there is no textual diff to display."
        );
    }

    format!(
        "Git still reports `{current_path}` as changed, but returned no textual diff for the {} version.",
        section_id.as_key()
    )
}

fn is_git_diff_numstat_line(line: &str) -> bool {
    let mut fields = line.split('\t');
    let (Some(added), Some(deleted), Some(_path)) = (fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    let is_count = |value: &str| {
        value == "-" || (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
    };
    is_count(added) && is_count(deleted)
}

pub(crate) fn split_git_diff_summary_and_numstat(output: &str) -> (String, String) {
    let mut summary = String::new();
    let mut numstat = String::new();
    for line in output.lines() {
        let target = if is_git_diff_numstat_line(line) {
            &mut numstat
        } else {
            &mut summary
        };
        if !target.is_empty() {
            target.push('\n');
        }
        target.push_str(line);
    }
    (summary, numstat)
}

fn load_git_file_diff_summary_and_numstat(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    section_id: GitDiffSection,
) -> Result<(String, String), ApiError> {
    let pathspecs = collect_git_pathspecs(current_path, original_path);
    let mut command = git_literal_pathspec_command();
    command
        .arg("-C")
        .arg(repo_root)
        .arg("diff")
        .arg("--find-renames");
    if matches!(section_id, GitDiffSection::Staged) {
        command.arg("--cached");
    }

    let output = command
        .args(["--summary", "--numstat", "--"])
        .args(&pathspecs)
        .output()
        .map_err(|err| ApiError::internal(format!("failed to inspect git diff: {err}")))?;
    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout);
        return Ok(split_git_diff_summary_and_numstat(&text));
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr.is_empty() {
        Err(ApiError::internal("failed to inspect git diff"))
    } else {
        Err(ApiError::internal(format!(
            "failed to inspect git diff: {stderr}"
        )))
    }
}

/// Returns whether the selected diff contains a Git link (mode `160000`).
///
/// Querying the selected staged/unstaged side via `git diff --raw` handles
/// additions, removals, pointer moves, and dirty checked-out submodules
/// without depending on the submodule directory being populated.
fn git_diff_path_is_submodule(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    section_id: GitDiffSection,
) -> Result<bool, ApiError> {
    let pathspecs = collect_git_pathspecs(current_path, original_path);
    let mut command = git_literal_pathspec_command();
    command
        .arg("-C")
        .arg(repo_root)
        .arg("diff")
        .arg("--raw")
        .arg("--no-abbrev")
        .arg("--ignore-submodules=none");

    if matches!(section_id, GitDiffSection::Staged) {
        command.arg("--cached");
    }

    let output =
        command.arg("--").args(&pathspecs).output().map_err(|err| {
            ApiError::internal(format!("failed to inspect git diff modes: {err}"))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return if stderr.is_empty() {
            Err(ApiError::internal("failed to inspect git diff modes"))
        } else {
            Err(ApiError::internal(format!(
                "failed to inspect git diff modes: {stderr}"
            )))
        };
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(git_raw_diff_line_is_submodule))
}

pub(crate) fn git_diff_request_requires_submodule_probe(
    section_id: GitDiffSection,
    status_code: Option<&str>,
) -> bool {
    !matches!(section_id, GitDiffSection::Unstaged) || status_code != Some("?")
}

fn git_raw_diff_line_is_submodule(line: &str) -> bool {
    let mut fields = line.split('\t').next().unwrap_or(line).split_whitespace();
    let old_mode = fields.next().and_then(|value| value.strip_prefix(':'));
    let new_mode = fields.next();
    old_mode.is_some_and(git_mode_is_submodule) || new_mode.is_some_and(git_mode_is_submodule)
}

fn git_mode_is_submodule(mode: &str) -> bool {
    mode == "160000"
}

/// Builds untracked Git diff.
pub(crate) fn build_untracked_git_diff(
    repo_root: &FsPath,
    current_path: &str,
) -> Result<String, ApiError> {
    // Untracked diffs share the document read cap. This keeps a new large file
    // from turning the diff endpoint into an unbounded in-memory patch builder.
    let content = read_git_worktree_bytes(repo_root, current_path)?;
    let content = String::from_utf8_lossy(&content);
    let lines: Vec<&str> = content.lines().collect();
    let mut diff_lines = vec![
        format!("diff --git a/{current_path} b/{current_path}"),
        "new file mode 100644".to_owned(),
        "--- /dev/null".to_owned(),
        format!("+++ b/{current_path}"),
    ];

    if !lines.is_empty() {
        diff_lines.push(format!("@@ -0,0 +1,{} @@", lines.len()));
        diff_lines.extend(lines.into_iter().map(|line| format!("+{line}")));
    }

    if !content.is_empty() && !content.ends_with('\n') {
        diff_lines.push(r"\ No newline at end of file".to_owned());
    }

    Ok(diff_lines.join("\n"))
}

/// Loads full document sides for a Git diff.
fn load_git_diff_document_content(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    status_code: Option<&str>,
    section_id: GitDiffSection,
) -> Result<GitDiffDocumentContent, ApiError> {
    let normalized_status = status_code.unwrap_or("M");
    let before = match section_id {
        GitDiffSection::Staged => {
            if normalized_status == "A" {
                read_git_diff_document_side(repo_root, GitDiffDocumentSideSpec::Empty)
            } else {
                let before_path = original_path.unwrap_or(current_path);
                read_git_diff_document_side(repo_root, GitDiffDocumentSideSpec::Head(before_path))
            }
        }
        GitDiffSection::Unstaged => {
            if normalized_status == "?" {
                read_git_diff_document_side(repo_root, GitDiffDocumentSideSpec::Empty)
            } else {
                read_git_diff_document_side(repo_root, GitDiffDocumentSideSpec::Index(current_path))
            }
        }
    }?;

    let after = match section_id {
        GitDiffSection::Staged => {
            if normalized_status == "D" {
                read_git_diff_document_side(repo_root, GitDiffDocumentSideSpec::Empty)
            } else {
                read_git_diff_document_side(repo_root, GitDiffDocumentSideSpec::Index(current_path))
            }
        }
        GitDiffSection::Unstaged => {
            if normalized_status == "D" {
                read_git_diff_document_side(repo_root, GitDiffDocumentSideSpec::Empty)
            } else {
                read_git_diff_document_side(
                    repo_root,
                    GitDiffDocumentSideSpec::Worktree(current_path),
                )
            }
        }
    }?;
    let edit_blocked_reason =
        git_diff_document_edit_blocked_reason(repo_root, current_path, original_path, section_id)?;

    Ok(GitDiffDocumentContent {
        before,
        after,
        can_edit: edit_blocked_reason.is_none(),
        edit_blocked_reason,
        is_complete_document: true,
        note: None,
    })
}

/// Explains why a rendered Git document diff cannot be edited.
fn git_diff_document_edit_blocked_reason(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    section_id: GitDiffSection,
) -> Result<Option<String>, ApiError> {
    if !matches!(section_id, GitDiffSection::Staged) {
        return Ok(None);
    }

    if git_path_has_unstaged_worktree_changes(repo_root, current_path, original_path)? {
        return Ok(Some(
            "This staged Markdown diff is read-only because the worktree has unstaged changes for this file."
                .to_owned(),
        ));
    }

    Ok(None)
}

/// Checks whether the worktree differs from the index for a Git path.
fn git_path_has_unstaged_worktree_changes(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
) -> Result<bool, ApiError> {
    let pathspecs = collect_git_pathspecs(current_path, original_path);
    let output = git_literal_pathspec_command()
        .arg("-C")
        .arg(repo_root)
        .arg("diff")
        .arg("--quiet")
        .arg("--")
        .args(&pathspecs)
        .output()
        .map_err(|err| {
            ApiError::internal(format!("failed to inspect unstaged git changes: {err}"))
        })?;

    if output.status.success() {
        return Ok(false);
    }

    if output.status.code() == Some(1) {
        return Ok(true);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr.is_empty() {
        Err(ApiError::internal("failed to inspect unstaged git changes"))
    } else {
        Err(ApiError::internal(format!(
            "failed to inspect unstaged git changes: {stderr}"
        )))
    }
}

/// Represents the side of a Git document diff to read.
enum GitDiffDocumentSideSpec<'a> {
    Empty,
    Head(&'a str),
    Index(&'a str),
    Worktree(&'a str),
}

/// Reads one full document side for a Git diff.
fn read_git_diff_document_side(
    repo_root: &FsPath,
    spec: GitDiffDocumentSideSpec<'_>,
) -> Result<GitDiffDocumentSide, ApiError> {
    match spec {
        GitDiffDocumentSideSpec::Empty => Ok(GitDiffDocumentSide {
            content: String::new(),
            source: GitDiffDocumentSideSource::Empty,
        }),
        GitDiffDocumentSideSpec::Head(path) => Ok(GitDiffDocumentSide {
            content: read_git_object_text(repo_root, "HEAD", path)?,
            source: GitDiffDocumentSideSource::Head,
        }),
        GitDiffDocumentSideSpec::Index(path) => Ok(GitDiffDocumentSide {
            content: read_git_index_text(repo_root, path)?,
            source: GitDiffDocumentSideSource::Index,
        }),
        GitDiffDocumentSideSpec::Worktree(path) => Ok(GitDiffDocumentSide {
            content: read_git_worktree_text(repo_root, path)?,
            source: GitDiffDocumentSideSource::Worktree,
        }),
    }
}

/// Reads a UTF-8 Git object as text.
pub(crate) fn read_git_object_text(
    repo_root: &FsPath,
    revision: &str,
    path: &str,
) -> Result<String, ApiError> {
    let object_path = normalize_git_object_path(path);
    let spec = format!("{revision}:{object_path}");
    read_git_spec_text(repo_root, &spec, "git object")
}

/// Reads a UTF-8 Git index blob as text.
pub(crate) fn read_git_index_text(repo_root: &FsPath, path: &str) -> Result<String, ApiError> {
    let object_path = normalize_git_object_path(path);
    let spec = format!(":{object_path}");
    read_git_spec_text(repo_root, &spec, "git index object")
}

const GIT_STDERR_CAPTURE_MAX_BYTES: usize = 64 * 1024;

/// Reads a UTF-8 Git spec through a capped pipe.
fn read_git_spec_text(repo_root: &FsPath, spec: &str, label: &str) -> Result<String, ApiError> {
    use std::io::Read as _;

    let mut child = git_command()
        .arg("-C")
        .arg(repo_root)
        .arg("show")
        .arg(spec)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| ApiError::internal(format!("failed to read {label}: {err}")))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ApiError::internal(format!("failed to capture {label} output")))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ApiError::internal(format!("failed to capture {label} errors")))?;
    let stderr_thread = std::thread::spawn(move || {
        let mut content = Vec::new();
        let result = stderr
            .by_ref()
            .take(GIT_STDERR_CAPTURE_MAX_BYTES as u64 + 1)
            .read_to_end(&mut content);
        let truncated = content.len() > GIT_STDERR_CAPTURE_MAX_BYTES;
        if truncated {
            content.truncate(GIT_STDERR_CAPTURE_MAX_BYTES);
        }
        (content, truncated, result.err())
    });

    let mut content = Vec::new();
    let read_result = stdout
        .by_ref()
        .take(MAX_FILE_CONTENT_BYTES as u64 + 1)
        .read_to_end(&mut content);
    if let Err(err) = read_result {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_thread.join();
        return Err(ApiError::internal(format!("failed to read {label}: {err}")));
    }

    if content.len() > MAX_FILE_CONTENT_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_thread.join();
        return Err(ApiError::bad_request(format!(
            "{label} exceeds the {} MB read limit",
            MAX_FILE_CONTENT_BYTES / (1024 * 1024)
        ))
        .with_kind(ApiErrorKind::GitDocumentTooLarge));
    }

    drop(stdout);
    let wait_result = child.wait();
    let (stderr, stderr_truncated, stderr_error) = stderr_thread.join().map_err(|_| {
        ApiError::internal(format!("failed to read {label}: stderr reader panicked"))
    })?;
    let status =
        wait_result.map_err(|err| ApiError::internal(format!("failed to read {label}: {err}")))?;

    if status.success() {
        return decode_git_document_text(&content, label);
    }

    let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
    if is_missing_git_object_error(&stderr) {
        // Git document readers use NOT_FOUND as an internal "drop Markdown
        // enrichment" signal. The diff itself may still exist and should be
        // returned by the API boundary without document_content.
        return Err(ApiError::not_found(format!("{label} not found: {spec}"))
            .with_kind(ApiErrorKind::GitDocumentNotFound));
    }
    if let Some(err) = stderr_error {
        return Err(ApiError::internal(format!(
            "failed to read {label}: failed to drain git stderr: {err}"
        )));
    }
    if stderr.is_empty() {
        Err(ApiError::internal(format!("failed to read {label}")))
    } else if stderr_truncated {
        Err(ApiError::internal(format!(
            "failed to read {label}: {stderr}... [stderr truncated]"
        )))
    } else {
        Err(ApiError::internal(format!(
            "failed to read {label}: {stderr}"
        )))
    }
}

/// Reads a worktree file as text.
pub(crate) fn read_git_worktree_text(repo_root: &FsPath, path: &str) -> Result<String, ApiError> {
    let content = read_git_worktree_bytes(repo_root, path)?;
    decode_git_document_text(&content, "git worktree file")
}

/// Reads a worktree file or symlink without escaping the repository root.
fn read_git_worktree_bytes(repo_root: &FsPath, path: &str) -> Result<Vec<u8>, ApiError> {
    use std::io::Read as _;

    let file_path = repo_root.join(path);
    let canonical_repo_root = fs::canonicalize(repo_root).map_err(|err| {
        ApiError::internal(format!(
            "failed to canonicalize git repo root {}: {err}",
            repo_root.display()
        ))
    })?;
    ensure_worktree_parent_stays_in_repo(&canonical_repo_root, &file_path, path)?;
    let metadata = fs::symlink_metadata(&file_path)
        .map_err(|err| git_worktree_io_error("inspect", path, err))?;

    if metadata.file_type().is_symlink() {
        let canonical_target =
            canonicalize_worktree_path(&file_path, "worktree symlink target", path)?;
        ensure_canonical_path_starts_in_repo(
            &canonical_repo_root,
            &canonical_target,
            "worktree symlink target",
            path,
        )?;
        let target_metadata = fs::metadata(&canonical_target)
            .map_err(|err| git_worktree_io_error("inspect symlink target", path, err))?;
        if !target_metadata.is_file() {
            return Err(ApiError::not_found(format!(
                "git worktree symlink target is not a file: {path}"
            ))
            .with_kind(ApiErrorKind::GitDocumentNotFile));
        }
        ensure_git_document_bytes_within_limit(
            target_metadata.len(),
            "git worktree symlink target",
        )?;
        return read_capped_worktree_file(&canonical_target, path, "git worktree symlink target");
    }

    if !metadata.is_file() {
        // NOT_FOUND here means "this path is not an enrichable worktree
        // document"; load_git_diff_for_request maps that to document_content
        // fallback instead of treating the whole diff as missing.
        return Err(
            ApiError::not_found(format!("git worktree path is not a file: {path}"))
                .with_kind(ApiErrorKind::GitDocumentNotFile),
        );
    }

    ensure_git_document_bytes_within_limit(metadata.len(), "git worktree file")?;
    ensure_worktree_path_stays_in_repo(&canonical_repo_root, &file_path, path)?;
    // Unix opens reject symlink swaps with O_NOFOLLOW. On Windows the remaining
    // swap window is accepted under the local single-user threat model.
    let file = open_worktree_file(&file_path, path, "git worktree file")?;
    let mut content = Vec::new();
    file.take(MAX_FILE_CONTENT_BYTES as u64 + 1)
        .read_to_end(&mut content)
        .map_err(|err| git_worktree_io_error("read", path, err))?;
    ensure_git_document_bytes_within_limit(content.len() as u64, "git worktree file")?;
    Ok(content)
}

/// Ensures the worktree entry's parent resolves inside the Git repository root.
fn ensure_worktree_parent_stays_in_repo(
    canonical_repo_root: &FsPath,
    file_path: &FsPath,
    relative_path: &str,
) -> Result<(), ApiError> {
    let Some(parent_path) = file_path.parent() else {
        return Err(ApiError::internal(format!(
            "failed to resolve parent for git worktree file {relative_path}"
        )));
    };
    let canonical_parent =
        canonicalize_worktree_path(parent_path, "worktree parent", relative_path)?;
    ensure_canonical_path_starts_in_repo(
        canonical_repo_root,
        &canonical_parent,
        "worktree parent",
        relative_path,
    )
}

/// Ensures a regular worktree path resolves inside the Git repository root.
fn ensure_worktree_path_stays_in_repo(
    canonical_repo_root: &FsPath,
    file_path: &FsPath,
    relative_path: &str,
) -> Result<(), ApiError> {
    let canonical_file = canonicalize_worktree_path(file_path, "worktree file", relative_path)?;
    ensure_canonical_path_starts_in_repo(
        canonical_repo_root,
        &canonical_file,
        "worktree file",
        relative_path,
    )
}

/// Canonicalizes a worktree path for repository containment checks.
fn canonicalize_worktree_path(
    path: &FsPath,
    label: &str,
    relative_path: &str,
) -> Result<PathBuf, ApiError> {
    fs::canonicalize(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ApiError::not_found(format!("git {label} not found: {relative_path}"))
                .with_kind(ApiErrorKind::GitDocumentNotFound)
        } else {
            ApiError::internal(format!(
                "failed to canonicalize git {label} {relative_path}: {err}"
            ))
        }
    })
}

/// Status codes that qualify for Markdown-enrichment degradation even when
/// the originating `ApiError` carries no `ApiErrorKind`. Both
/// [`should_degrade_git_diff_document_enrichment_error`] and
/// [`git_diff_document_enrichment_note`] consult this list, so adding a new
/// degraded status updates both sites in lockstep. Server errors (`5xx`)
/// are handled separately by `StatusCode::is_server_error`.
pub(crate) const DEGRADED_UNTAGGED_STATUSES: &[StatusCode] =
    &[StatusCode::BAD_REQUEST, StatusCode::NOT_FOUND];

fn is_untagged_degradable_status(status: StatusCode) -> bool {
    DEGRADED_UNTAGGED_STATUSES.contains(&status)
}

pub(crate) fn git_diff_document_enrichment_note(error: &ApiError) -> Option<String> {
    match error.kind {
        Some(ApiErrorKind::GitDocumentTooLarge) => Some(
            "Rendered Markdown is unavailable because the document exceeds the 10 MB read limit."
                .to_owned(),
        ),
        Some(ApiErrorKind::GitDocumentBecameSymlink) => Some(
            "Rendered Markdown is unavailable because the file changed to a symlink while loading."
                .to_owned(),
        ),
        Some(ApiErrorKind::GitDocumentInvalidUtf8) => Some(
            "Rendered Markdown is unavailable because the document is not valid UTF-8.".to_owned(),
        ),
        Some(ApiErrorKind::GitDocumentNotFile) => Some(
            "Rendered Markdown is unavailable because the path is not a regular file.".to_owned(),
        ),
        Some(ApiErrorKind::GitDocumentNotFound) => Some(
            "Rendered Markdown is unavailable because the document could not be found.".to_owned(),
        ),
        Some(
            ApiErrorKind::LocalSessionMissing
            | ApiErrorKind::OutputLimitExceeded { .. }
            | ApiErrorKind::TestRunWaitRegistrationUnavailable
            | ApiErrorKind::FederationMailboxUpgradeRequired
            | ApiErrorKind::FederationMailboxWriterAdmission
            | ApiErrorKind::FederationMailboxDirectoryFence
            | ApiErrorKind::FederationMailboxCentralDurability
            | ApiErrorKind::FederationMailboxReadExpired
            | ApiErrorKind::FederationMailboxReadConflict
            | ApiErrorKind::FederationMailboxReadNotFound
            | ApiErrorKind::NativeMailboxRouteMiss
            | ApiErrorKind::UnknownNativeMailboxLocator
            | ApiErrorKind::NativeMailboxHomeAssociationMissing
            | ApiErrorKind::MailboxParticipantRetiredDuringRead { .. }
            | ApiErrorKind::RemoteConnectionUnavailable
            | ApiErrorKind::FederationSshCleanupUnknown
            | ApiErrorKind::AcceptanceEvaluationFirstBriefUnacknowledged
            | ApiErrorKind::AcceptanceEvaluationNamedRootTurnPending
            | ApiErrorKind::AcceptanceEvaluationNamedRootSightingUnavailable
            | ApiErrorKind::FederationExpectedVersionRequired
            | ApiErrorKind::FederationVersionConflict
            | ApiErrorKind::FederationCentralStale
            | ApiErrorKind::FederationCentralMismatch
            | ApiErrorKind::FederationInvalidBinding
            | ApiErrorKind::FederationExecutorAssociationRetired
            | ApiErrorKind::EngramStoreTransient
            | ApiErrorKind::FederationBoundSessions
            | ApiErrorKind::EngramSourceOwnerUnconfigured,
        ) => None,
        None if error.status.is_server_error() => {
            Some("Rendered Markdown is unavailable due to a read error.".to_owned())
        }
        None if is_untagged_degradable_status(error.status) => {
            Some("Rendered Markdown is unavailable.".to_owned())
        }
        None => None,
    }
}

pub(crate) fn should_degrade_git_diff_document_enrichment_error(error: &ApiError) -> bool {
    is_untagged_degradable_status(error.status) || error.status.is_server_error()
}

/// Ensures a canonicalized path starts inside the canonical Git repository root.
fn ensure_canonical_path_starts_in_repo(
    canonical_repo_root: &FsPath,
    canonical_path: &FsPath,
    label: &str,
    relative_path: &str,
) -> Result<(), ApiError> {
    if !canonical_path.starts_with(&canonical_repo_root) {
        return Err(ApiError::bad_request(format!(
            "git {label} escapes repository root: {relative_path}"
        )));
    }

    Ok(())
}

/// Opens a regular worktree file for reading.
#[cfg(unix)]
fn open_worktree_file(
    file_path: &FsPath,
    relative_path: &str,
    label: &str,
) -> Result<fs::File, ApiError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(file_path)
    {
        Ok(file) => Ok(file),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => Err(ApiError::bad_request(format!(
            "{label} changed to a symlink: {relative_path}"
        ))
        .with_kind(ApiErrorKind::GitDocumentBecameSymlink)),
        Err(err) => Err(git_worktree_io_error("open", relative_path, err)),
    }
}

/// Opens a regular worktree file for reading.
#[cfg(not(unix))]
fn open_worktree_file(
    file_path: &FsPath,
    relative_path: &str,
    _label: &str,
) -> Result<fs::File, ApiError> {
    fs::File::open(file_path).map_err(|err| git_worktree_io_error("open", relative_path, err))
}

/// Reads a worktree file through the shared document byte cap.
fn read_capped_worktree_file(
    file_path: &FsPath,
    relative_path: &str,
    label: &str,
) -> Result<Vec<u8>, ApiError> {
    use std::io::Read as _;

    let file = open_worktree_file(file_path, relative_path, label)?;
    let mut content = Vec::new();
    file.take(MAX_FILE_CONTENT_BYTES as u64 + 1)
        .read_to_end(&mut content)
        .map_err(|err| git_worktree_io_error("read", relative_path, err))?;
    ensure_git_document_bytes_within_limit(content.len() as u64, label)?;
    Ok(content)
}

/// Maps worktree I/O errors to API-safe, repo-relative messages.
fn git_worktree_io_error(action: &str, relative_path: &str, err: std::io::Error) -> ApiError {
    if err.kind() == std::io::ErrorKind::NotFound {
        ApiError::not_found(format!("git worktree path not found: {relative_path}"))
            .with_kind(ApiErrorKind::GitDocumentNotFound)
    } else {
        ApiError::internal(format!(
            "failed to {action} git worktree file {relative_path}: {err}"
        ))
    }
}

/// Enforces the file read ceiling on Git document enrichment.
fn ensure_git_document_bytes_within_limit(size: u64, label: &str) -> Result<(), ApiError> {
    if size > MAX_FILE_CONTENT_BYTES as u64 {
        return Err(ApiError::bad_request(format!(
            "{label} exceeds the {} MB read limit",
            MAX_FILE_CONTENT_BYTES / (1024 * 1024)
        ))
        .with_kind(ApiErrorKind::GitDocumentTooLarge));
    }

    Ok(())
}

/// Decodes Git document bytes only when they are valid UTF-8.
fn decode_git_document_text(content: &[u8], label: &str) -> Result<String, ApiError> {
    std::str::from_utf8(content)
        .map(|text| text.to_owned())
        .map_err(|_| {
            ApiError::bad_request(format!("{label} is not valid UTF-8"))
                .with_kind(ApiErrorKind::GitDocumentInvalidUtf8)
        })
}

/// Checks whether git reported a missing object/path.
fn is_missing_git_object_error(stderr: &str) -> bool {
    let normalized = stderr.to_ascii_lowercase();
    normalized.contains("not a valid object name")
        || normalized.contains("invalid object name")
        || normalized.contains("unknown revision")
        || normalized.contains("does not exist (neither on disk nor in the index)")
        || normalized.contains("does not exist in")
        || normalized.contains("path")
            && normalized.contains("exists on disk")
            && normalized.contains("but not in")
}

/// Builds a Git command with stable stderr wording for parsed error paths.
pub(crate) fn git_command() -> Command {
    let mut command = Command::new("git");
    command.env("LC_ALL", "C").env("LANG", "C");
    // Disposable fixtures can live inside this checkout's ignored .tmp tree.
    // A fixture with no repository must not discover the enclosing checkout.
    #[cfg(test)]
    {
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(name);
            }
        }
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        command
            .env("GIT_CONFIG_GLOBAL", null)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_CEILING_DIRECTORIES", test_temp_dir());
    }
    command
}

/// Builds a Git command that treats caller-provided pathspecs as literal paths.
fn git_literal_pathspec_command() -> Command {
    let mut command = git_command();
    command.env("GIT_LITERAL_PATHSPECS", "1");
    command
}

/// Normalizes a repository-relative path for Git object lookups.
fn normalize_git_object_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Reverts Git file action.
pub(crate) fn revert_git_file_action(
    repo_root: &FsPath,
    current_path: &str,
    original_path: Option<&str>,
    status_code: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(original_path) = original_path.filter(|original| *original != current_path) {
        run_git_pathspec_command(
            repo_root,
            &["restore", "--worktree", "--source=HEAD"],
            &[original_path.to_owned()],
            "failed to restore the original git path",
        )?;
    }

    if status_code.is_some_and(|status| status.trim() == "?") {
        run_git_pathspec_command(
            repo_root,
            &["clean", "-f"],
            &[current_path.to_owned()],
            "failed to remove untracked git path",
        )?;
    } else {
        run_git_pathspec_command(
            repo_root,
            &["restore", "--worktree", "--source=HEAD"],
            &[current_path.to_owned()],
            "failed to revert git changes",
        )?;
    }

    Ok(())
}

/// Runs Git pathspec command.
pub(crate) fn run_git_pathspec_command(
    repo_root: &FsPath,
    args: &[&str],
    pathspecs: &[String],
    error_context: &str,
) -> Result<(), ApiError> {
    let output = git_literal_pathspec_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .arg("--")
        .args(pathspecs)
        .output()
        .map_err(|err| ApiError::internal(format!("{error_context}: {err}")))?;

    if output.status.success() {
        return Ok(());
    }

    let detail = extract_git_command_error(&output);

    if detail.is_empty() {
        Err(ApiError::internal(error_context))
    } else {
        Err(ApiError::internal(format!("{error_context}: {detail}")))
    }
}

/// Returns whether staged Git changes.
pub(crate) fn has_staged_git_changes(status: &GitStatusResponse) -> bool {
    status.files.iter().any(|file| file.index_status.is_some())
}

/// Extracts Git command error.
pub(crate) fn extract_git_command_error(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !stderr.is_empty() {
        return stderr;
    }

    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Builds Git commit summary.
pub(crate) fn build_git_commit_summary(message: &str) -> String {
    let headline = message.lines().next().unwrap_or("").trim();
    if headline.is_empty() {
        "Created commit.".to_owned()
    } else {
        format!("Created commit: {headline}")
    }
}

/// Pushes Git repo.
#[cfg(test)]
pub(crate) fn push_git_repo(workdir: &FsPath) -> Result<GitRepoActionResponse, ApiError> {
    let workdir = normalize_git_workdir_path(workdir)?;
    let Some(repo_root) = resolve_git_repo_root(&workdir)? else {
        return Err(ApiError::bad_request("no git repository found"));
    };
    push_git_repo_for_root(&workdir, &repo_root)
}

/// Pushes Git repo using a pre-resolved repository root.
pub(crate) fn push_git_repo_for_root(
    workdir: &FsPath,
    repo_root: &FsPath,
) -> Result<GitRepoActionResponse, ApiError> {
    let status_before = load_git_status_for_repo_root(workdir, Some(repo_root), false)?;
    run_git_repo_command(repo_root, &["push"], "failed to push git changes")?;
    let status = load_git_status_for_path(workdir)?;
    Ok(GitRepoActionResponse {
        summary: build_git_push_summary(&status_before, &status),
        status,
    })
}

/// Syncs Git repo.
#[cfg(test)]
pub(crate) fn sync_git_repo(workdir: &FsPath) -> Result<GitRepoActionResponse, ApiError> {
    let workdir = normalize_git_workdir_path(workdir)?;
    let Some(repo_root) = resolve_git_repo_root(&workdir)? else {
        return Err(ApiError::bad_request("no git repository found"));
    };
    sync_git_repo_for_root(&workdir, &repo_root)
}

/// Syncs Git repo using a pre-resolved repository root.
pub(crate) fn sync_git_repo_for_root(
    workdir: &FsPath,
    repo_root: &FsPath,
) -> Result<GitRepoActionResponse, ApiError> {
    let status_before = load_git_status_for_repo_root(workdir, Some(repo_root), false)?;
    if status_before.upstream.is_none() {
        return Err(ApiError::bad_request(
            "git sync requires a tracking upstream branch",
        ));
    }

    run_git_repo_command(
        repo_root,
        &["pull", "--ff-only"],
        "failed to pull git changes",
    )?;
    run_git_repo_command(repo_root, &["push"], "failed to push git changes")?;
    let status = load_git_status_for_path(workdir)?;
    Ok(GitRepoActionResponse {
        summary: build_git_sync_summary(&status_before, &status),
        status,
    })
}

/// Runs Git repo command.
fn run_git_repo_command(
    repo_root: &FsPath,
    args: &[&str],
    error_context: &str,
) -> Result<(), ApiError> {
    let output = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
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

/// Builds Git push summary.
fn build_git_push_summary(
    status_before: &GitStatusResponse,
    status_after: &GitStatusResponse,
) -> String {
    let branch = status_after
        .branch
        .as_deref()
        .or(status_before.branch.as_deref());
    let upstream = status_after
        .upstream
        .as_deref()
        .or(status_before.upstream.as_deref());
    build_git_repo_action_summary("Pushed", branch, upstream)
}

/// Builds Git sync summary.
fn build_git_sync_summary(
    status_before: &GitStatusResponse,
    status_after: &GitStatusResponse,
) -> String {
    let branch = status_after
        .branch
        .as_deref()
        .or(status_before.branch.as_deref());
    let upstream = status_after
        .upstream
        .as_deref()
        .or(status_before.upstream.as_deref());
    build_git_repo_action_summary("Synced", branch, upstream)
}

/// Builds Git repo action summary.
fn build_git_repo_action_summary(
    verb: &str,
    branch: Option<&str>,
    upstream: Option<&str>,
) -> String {
    match (branch, upstream) {
        (Some(branch), Some(upstream)) => format!("{verb} {branch} with {upstream}."),
        (Some(branch), None) => format!("{verb} {branch}."),
        _ => format!("{verb} git repository."),
    }
}

/// Classifies a non-zero `git rev-parse` exit into `Ok(None)` when outside a
/// Git repository or `Err(ApiError::internal)` otherwise.
fn handle_git_rev_parse_failure<T>(stderr: &[u8]) -> Result<Option<T>, ApiError> {
    let stderr = String::from_utf8_lossy(stderr);
    let trimmed = stderr.trim();
    if trimmed.contains("not a git repository") {
        return Ok(None);
    }

    Err(ApiError::internal(format!(
        "git rev-parse failed: {trimmed}"
    )))
}

/// Validates a two-line `--path-format=absolute --show-toplevel --git-common-dir`
/// stdout payload on Windows. Returns `None` when older Git echoes an unsupported
/// option or emits relative/unexpected output so the caller can fall back safely.
#[cfg(any(windows, test))]
fn parse_windows_repo_root_and_common_dir(stdout: &str) -> Option<(PathBuf, String)> {
    let trimmed = stdout.strip_suffix('\n').unwrap_or(stdout);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    let mut lines = trimmed
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let repo_root = lines.next()?;
    let common_dir = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    if repo_root.is_empty()
        || common_dir.is_empty()
        || repo_root.starts_with('-')
        || common_dir.starts_with('-')
    {
        return None;
    }
    if !is_windows_or_native_absolute_path(repo_root)
        || !is_windows_or_native_absolute_path(common_dir)
    {
        return None;
    }
    Some((PathBuf::from(repo_root), common_dir.to_owned()))
}

#[cfg(any(windows, test))]
fn is_windows_or_native_absolute_path(path: &str) -> bool {
    if FsPath::new(path).is_absolute() {
        return true;
    }
    let bytes = path.as_bytes();
    let is_drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\');
    let is_unc = path.starts_with("\\\\") || path.starts_with("//");
    is_drive_root || is_unc
}

/// Resolves Git repo root.
pub(crate) fn resolve_git_repo_root(workdir: &FsPath) -> Result<Option<PathBuf>, ApiError> {
    let output = git_command()
        .arg("-C")
        .arg(workdir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|err| ApiError::internal(format!("failed to run git rev-parse: {err}")))?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let repo_root = stdout.strip_suffix('\n').unwrap_or(&stdout);
        #[cfg(windows)]
        let repo_root = repo_root.strip_suffix('\r').unwrap_or(repo_root);
        return Ok((!repo_root.is_empty()).then(|| PathBuf::from(repo_root)));
    }

    handle_git_rev_parse_failure(&output.stderr)
}

/// Resolves Git repo root and, on Windows, also returns the absolute common Git
/// directory from the same `rev-parse` invocation so callers can check Windows
/// worktree path limits without spawning a second `git rev-parse`.
pub(crate) fn resolve_git_repo_root_and_common_dir(
    workdir: &FsPath,
) -> Result<Option<(PathBuf, Option<String>)>, ApiError> {
    #[cfg(windows)]
    {
        let output = git_command()
            .arg("-C")
            .arg(workdir)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-common-dir",
            ])
            .output()
            .map_err(|err| ApiError::internal(format!("failed to run git rev-parse: {err}")))?;

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some((repo_root, common_dir)) = parse_windows_repo_root_and_common_dir(&stdout) {
                return Ok(Some((repo_root, Some(common_dir))));
            }
            return Ok(resolve_git_repo_root(workdir)?.map(|root| (root, None)));
        }

        handle_git_rev_parse_failure(&output.stderr)
    }
    #[cfg(not(windows))]
    {
        Ok(resolve_git_repo_root(workdir)?.map(|root| (root, None)))
    }
}

/// Normalizes Git status code.
fn normalize_git_status_code(code: char) -> Option<String> {
    match code {
        ' ' | '.' => None,
        other => Some(other.to_string()),
    }
}

#[cfg(test)]
mod git_consolidation_tests {
    use super::*;

    #[test]
    fn split_git_diff_summary_and_numstat_separates_mode_and_binary_lines() {
        let combined = "-\t-\tmode change.bin\n mode change 100644 => 100755 script.sh\n";
        let (summary, numstat) = split_git_diff_summary_and_numstat(combined);
        assert_eq!(summary, " mode change 100644 => 100755 script.sh");
        assert_eq!(numstat, "-\t-\tmode change.bin");

        let binary_only = "-\t-\tmode change.bin\n";
        let (summary, numstat) = split_git_diff_summary_and_numstat(binary_only);
        assert_eq!(summary, "");
        assert_eq!(numstat, "-\t-\tmode change.bin");
        assert!(
            empty_git_diff_reason(
                "mode change.bin",
                GitDiffSection::Unstaged,
                false,
                true,
                &summary,
                &numstat,
            )
            .contains("binary change")
        );
    }

    #[test]
    fn parse_windows_repo_root_and_common_dir_validates_two_absolute_paths() {
        assert_eq!(
            parse_windows_repo_root_and_common_dir("C:/repo/wt\nC:/repo/.git\n"),
            Some((PathBuf::from("C:/repo/wt"), "C:/repo/.git".to_owned()))
        );
        assert_eq!(
            parse_windows_repo_root_and_common_dir("C:\\repo\\wt\r\nC:\\repo\\.git\r\n"),
            Some((PathBuf::from("C:\\repo\\wt"), "C:\\repo\\.git".to_owned()))
        );
        // Older Git predating `--path-format=absolute` echoes the option as line 1.
        assert_eq!(
            parse_windows_repo_root_and_common_dir("--path-format=absolute\nC:/repo/wt\n.git\n"),
            None
        );
        // Relative common-dir or missing second line must fall back.
        assert_eq!(
            parse_windows_repo_root_and_common_dir("C:/repo/wt\n.git\n"),
            None
        );
        assert_eq!(
            parse_windows_repo_root_and_common_dir("--path-format=absolute\nC:/repo/.git\n"),
            None
        );
        assert_eq!(parse_windows_repo_root_and_common_dir("C:/repo/wt\n"), None);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_git_repo_root_and_common_dir_matches_separate_queries_for_linked_worktree() {
        let root = TestTempRoot::create("termal-git-root-common-dir");
        let main_repo = root.join("main");
        let linked_wt = root.join("linked-wt");
        fs::create_dir(&main_repo).unwrap();

        let run_git = |cwd: &FsPath, args: &[&str]| {
            let output = git_command()
                .arg("-C")
                .arg(cwd)
                .args(args)
                .output()
                .expect("git command should execute");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };

        run_git(&main_repo, &["init", "--quiet"]);
        run_git(&main_repo, &["config", "user.name", "Test"]);
        run_git(&main_repo, &["config", "user.email", "test@example.com"]);
        fs::write(main_repo.join("README.md"), "hello\n").unwrap();
        run_git(&main_repo, &["add", "README.md"]);
        run_git(&main_repo, &["commit", "--quiet", "-m", "init"]);
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                linked_wt.to_str().unwrap(),
                "HEAD",
            ],
        );

        let subdir = linked_wt.join("nested");
        fs::create_dir(&subdir).unwrap();

        let (combined_root, combined_common_dir) = resolve_git_repo_root_and_common_dir(&subdir)
            .expect("combined rev-parse should succeed")
            .expect("linked worktree subdir should resolve inside repo");
        let separate_root = resolve_git_repo_root(&subdir)
            .expect("separate rev-parse should succeed")
            .expect("linked worktree subdir should resolve root");
        assert_eq!(
            fs::canonicalize(&combined_root).unwrap(),
            fs::canonicalize(&separate_root).unwrap()
        );
        let common_dir =
            combined_common_dir.expect("Windows combined query should return common dir");
        assert_eq!(
            fs::canonicalize(&common_dir).unwrap(),
            fs::canonicalize(main_repo.join(".git")).unwrap()
        );

        // Passing a file directly to resolve_git_repo_root must fail, preserving push/sync rejection.
        let file_path = linked_wt.join("README.md");
        assert!(resolve_git_repo_root(&file_path).is_err());
    }
}
