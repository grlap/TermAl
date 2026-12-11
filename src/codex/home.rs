// Codex home directory setup + shared runtime stderr formatting.
//
// Codex keeps per-user state under `$CODEX_HOME` (or
// `~/.codex` by default): auth tokens, persisted threads,
// settings, MCP configuration, etc. TermAl needs a *writable*
// Codex home that is isolated from the user's real `~/.codex`
// for two reasons:
//
// 1. TermAl sessions should not accidentally mutate the user's
//    directly-invoked `codex` state (e.g. the thread index).
// 2. Different scopes within TermAl (one per session workdir,
//    one per project, etc.) want their own thread history.
//
// The `resolve_termal_codex_home` path lives under TermAl's data
// dir with a scope-specific subdirectory, and
// `prepare_termal_codex_home` + `seed_termal_codex_home_from` copy
// the user's baseline Codex home (auth tokens, config) into it on
// first use. The `sync_codex_home_*` helpers are the recursive copy
// routines that preserve permissions and skip already-current files.
//
// `runtime_stderr_timestamp` + `format_runtime_stderr_prefix` are
// shared formatters used by the Codex + Claude + ACP stderr forwarders
// to tag every line with `[YYYY-MM-DDTHH:MM:SS label]` so interleaved
// subprocess output is navigable.

use crate::coordination::instructions::render_termal_host_guidance;
#[cfg(test)]
use crate::test_support::temp_paths::test_temp_dir;
use anyhow::{Context, Result, anyhow, bail};
use chrono::Local;
use std::fs;
use std::io::{self, Write};
use std::path::{Path as FsPath, PathBuf};
use uuid::Uuid;

pub(crate) const TERMAL_CODEX_AGENTS_SECTION_START: &str =
    "<!-- BEGIN TERMAL MANAGED COORDINATION INSTRUCTIONS -->";
pub(crate) const TERMAL_CODEX_AGENTS_SECTION_END: &str =
    "<!-- END TERMAL MANAGED COORDINATION INSTRUCTIONS -->";
pub(crate) fn termal_codex_agents_section() -> String {
    format!(
        "{TERMAL_CODEX_AGENTS_SECTION_START}\n## TermAl coordination\n\n{}\n{TERMAL_CODEX_AGENTS_SECTION_END}",
        render_termal_host_guidance()
    )
}

/// Resolves source Codex home dir.
pub(crate) fn resolve_source_codex_home_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CODEX_HOME") {
        return Ok(PathBuf::from(path));
    }

    let home = resolve_home_dir().ok_or_else(|| anyhow!("could not determine home directory"))?;
    Ok(home.join(".codex"))
}

/// Resolves TermAl data dir.
#[cfg(not(test))]
pub(crate) fn resolve_termal_data_dir(default_workdir: &str) -> PathBuf {
    let base = resolve_home_dir().unwrap_or_else(|| PathBuf::from(default_workdir));
    base.join(".termal")
}

/// Under test the production data dir is never used: whatever a test reaches
/// through this owner (codex homes, stores, settings) lands in the test's own
/// temporary tree instead of the user's real `~/.termal`.
#[cfg(test)]
pub(crate) fn resolve_termal_data_dir(_default_workdir: &str) -> PathBuf {
    test_temp_dir().join("termal-data")
}

/// Resolves home dir.
fn resolve_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Returns the current stderr log timestamp.
pub(crate) fn runtime_stderr_timestamp() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

/// Formats a runtime stderr log prefix.
pub(crate) fn format_runtime_stderr_prefix(label: &str, timestamp: &str) -> String {
    format!("{label} stderr [{timestamp}]>")
}

/// Returns whether a runtime stderr line should be forwarded to TermAl stderr.
pub(crate) fn should_forward_runtime_stderr_line(label: &str, line: &str) -> bool {
    !(label == "codex" && is_codex_closed_stdin_tool_router_diagnostic(line))
}

fn is_codex_closed_stdin_tool_router_diagnostic(line: &str) -> bool {
    line.contains("ERROR codex_core::tools::router:")
        && line.contains("write_stdin failed:")
        && line.contains("stdin is closed for this session")
}

/// Resolves TermAl Codex home.
pub(crate) fn resolve_termal_codex_home(default_workdir: &str, scope: &str) -> PathBuf {
    resolve_termal_data_dir(default_workdir)
        .join("codex-home")
        .join(scope)
}

/// Prepares TermAl Codex home.
pub(crate) fn prepare_termal_codex_home(default_workdir: &str, scope: &str) -> Result<PathBuf> {
    prepare_codex_home(default_workdir, scope, CodexHomeAuth::Standalone)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodexHomeAuth {
    Standalone,
    Enrollment,
    Managed,
}

pub(crate) fn prepare_codex_home(
    default_workdir: &str,
    scope: &str,
    auth: CodexHomeAuth,
) -> Result<PathBuf> {
    let target_home = resolve_termal_codex_home(default_workdir, scope);
    let source_home = resolve_source_codex_home_dir().ok();
    prepare_codex_home_from(source_home.as_deref(), &target_home, auth)?;
    Ok(target_home)
}

pub(crate) fn prepare_codex_home_from(
    source_home: Option<&FsPath>,
    target_home: &FsPath,
    auth: CodexHomeAuth,
) -> Result<()> {
    if auth != CodexHomeAuth::Standalone {
        validate_managed_codex_home_path(target_home).map_err(|error| anyhow!(error))?;
    }
    match source_home {
        Some(source_home) => seed_codex_home(source_home, target_home, auth),
        None => {
            let target_agents = target_home.join("AGENTS.md");
            write_termal_codex_agents_file(Some(&target_agents), &target_agents)
        }
    }
}

/// Seeds TermAl Codex home from.
#[cfg(test)]
pub(crate) fn seed_termal_codex_home_from(
    source_home: &FsPath,
    target_home: &FsPath,
) -> Result<()> {
    seed_codex_home(source_home, target_home, CodexHomeAuth::Standalone)
}

fn seed_codex_home(source_home: &FsPath, target_home: &FsPath, auth: CodexHomeAuth) -> Result<()> {
    fs::create_dir_all(target_home)
        .with_context(|| format!("failed to create `{}`", target_home.display()))?;
    let source_exists = source_home.exists();
    let source_home = fs::canonicalize(source_home).unwrap_or_else(|_| source_home.to_path_buf());
    let target_home = fs::canonicalize(target_home).unwrap_or_else(|_| target_home.to_path_buf());

    if source_exists && source_home != target_home {
        if auth == CodexHomeAuth::Standalone {
            sync_codex_home_entry(
                &source_home.join("auth.json"),
                &target_home.join("auth.json"),
            )?;
        }
        let source_config = source_home.join("config.toml");
        let target_config = target_home.join("config.toml");
        if auth == CodexHomeAuth::Managed {
            sync_managed_codex_config(&source_config, &target_config)?;
        } else {
            sync_codex_home_entry(&source_config, &target_config)?;
        }
        for name in ["models_cache.json", ".codex-global-state.json"] {
            sync_codex_home_entry(&source_home.join(name), &target_home.join(name))?;
        }

        for name in ["rules", "memories", "skills"] {
            sync_codex_home_entry(&source_home.join(name), &target_home.join(name))?;
        }
    }

    let target_agents = target_home.join("AGENTS.md");
    let source_agents = source_exists
        .then(|| source_home.join("AGENTS.md"))
        .unwrap_or_else(|| target_agents.clone());
    write_termal_codex_agents_file(Some(&source_agents), &target_agents)?;

    Ok(())
}

fn sync_managed_codex_config(source: &FsPath, target: &FsPath) -> Result<()> {
    use toml_edit::{DocumentMut, Item, Table, TableLike};

    // The managed file retains the provider and credential settings that
    // account enrollment verified. Ordinary preferences follow standalone.
    fn preserve_account_fields(current: Option<&dyn TableLike>, next: &mut dyn TableLike) {
        for key in [
            "api_key",
            "auth",
            "chatgpt_base_url",
            "cli_auth_credentials_store",
            "forced_chatgpt_workspace_id",
            "forced_login_method",
            "model_provider",
            "model_providers",
            "openai_base_url",
            "profile",
        ] {
            if let Some(item) = current.and_then(|table| table.get(key)) {
                next.insert(key, item.clone());
            } else {
                next.remove(key);
            }
        }
    }

    let source_text = match fs::read_to_string(source) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let target_text = match fs::read_to_string(target) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let mut next = source_text
        .parse::<DocumentMut>()
        .map_err(|_| anyhow!("standalone Codex config is not valid TOML"))?;
    let current = target_text
        .parse::<DocumentMut>()
        .map_err(|_| anyhow!("managed Codex config is not valid TOML"))?;
    preserve_account_fields(Some(current.as_table()), next.as_table_mut());

    let current_profiles = current
        .get("profiles")
        .and_then(|item| item.as_table_like());
    if let Some(profiles) = next
        .get_mut("profiles")
        .and_then(|item| item.as_table_like_mut())
    {
        for (name, profile) in profiles.iter_mut() {
            if let Some(profile) = profile.as_table_like_mut() {
                let old_profile = current_profiles
                    .and_then(|table| table.get(name.get()))
                    .and_then(|item| item.as_table_like());
                preserve_account_fields(old_profile, profile);
            }
        }
    }
    // A profile removed from standalone may still be selected by managed
    // Codex. Keep the managed selection usable.
    if let Some(name) = current.get("profile").and_then(|item| item.as_str())
        && let Some(profile) = current_profiles.and_then(|profiles| profiles.get(name))
        && next
            .get("profiles")
            .and_then(|profiles| profiles.get(name))
            .is_none()
    {
        next.as_table_mut()
            .entry("profiles")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| anyhow!("standalone Codex profiles is not a table"))?
            .insert(name, profile.clone());
    }
    let next = next.to_string();
    if next == target_text {
        return Ok(());
    }
    let temporary = target.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let permissions = fs::metadata(target)
            .or_else(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    fs::metadata(source)
                } else {
                    Err(error)
                }
            })?
            .permissions();
        file.set_permissions(permissions)?;
        file.write_all(next.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn strip_termal_codex_agents_section(contents: &str) -> String {
    let mut remaining = contents;
    let mut stripped = String::with_capacity(contents.len());
    while let Some(start) = remaining.find(TERMAL_CODEX_AGENTS_SECTION_START) {
        stripped.push_str(&remaining[..start]);
        let section_tail = &remaining[start + TERMAL_CODEX_AGENTS_SECTION_START.len()..];
        let Some(end_offset) = section_tail.find(TERMAL_CODEX_AGENTS_SECTION_END) else {
            stripped.push_str(&remaining[start..]);
            return stripped;
        };
        if section_tail
            .find(TERMAL_CODEX_AGENTS_SECTION_START)
            .is_some_and(|next_start| next_start < end_offset)
        {
            stripped.push_str(TERMAL_CODEX_AGENTS_SECTION_START);
            remaining = section_tail;
            continue;
        }
        remaining = &section_tail[end_offset + TERMAL_CODEX_AGENTS_SECTION_END.len()..];
    }
    stripped.push_str(remaining);
    stripped
}

fn write_termal_codex_agents_file(source: Option<&FsPath>, target: &FsPath) -> Result<()> {
    let source_contents = match source {
        Some(source) if source == target => fs::read_to_string(target).unwrap_or_default(),
        Some(source) => match fs::read_to_string(source) {
            Ok(contents) => contents,
            Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read `{}`", source.display()));
            }
        },
        None => String::new(),
    };
    let user_contents = strip_termal_codex_agents_section(&source_contents);
    let user_contents = user_contents.trim_end_matches(['\r', '\n']);
    let contents = if user_contents.is_empty() {
        format!("{}\n", termal_codex_agents_section())
    } else {
        format!("{user_contents}\n\n{}\n", termal_codex_agents_section())
    };

    if fs::read_to_string(target).ok().as_deref() == Some(contents.as_str()) {
        return Ok(());
    }
    if target.is_dir() {
        fs::remove_dir_all(target)
            .with_context(|| format!("failed to remove `{}`", target.display()))?;
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }
    fs::write(target, contents)
        .with_context(|| format!("failed to write `{}`", target.display()))?;
    Ok(())
}

/// Syncs Codex home entry.
fn sync_codex_home_entry(source: &FsPath, target: &FsPath) -> Result<()> {
    if !source.exists() {
        return Ok(());
    }

    let metadata =
        fs::metadata(source).with_context(|| format!("failed to read `{}`", source.display()))?;

    if metadata.is_dir() {
        sync_codex_home_directory(source, target)
    } else if metadata.is_file() {
        sync_codex_home_file(source, target, &metadata, false)
    } else {
        Ok(())
    }
}

/// Syncs Codex home directory.
fn sync_codex_home_directory(source: &FsPath, target: &FsPath) -> Result<()> {
    if target.is_file() {
        fs::remove_file(target)
            .with_context(|| format!("failed to remove `{}`", target.display()))?;
    }

    fs::create_dir_all(target)
        .with_context(|| format!("failed to create `{}`", target.display()))?;

    for entry in
        fs::read_dir(source).with_context(|| format!("failed to read `{}`", source.display()))?
    {
        let entry = entry?;
        sync_codex_home_entry(&entry.path(), &target.join(entry.file_name()))?;
    }

    Ok(())
}

/// Syncs Codex home file.
fn sync_codex_home_file(
    source: &FsPath,
    target: &FsPath,
    source_metadata: &fs::Metadata,
    replace: bool,
) -> Result<()> {
    let should_copy = match fs::metadata(target) {
        Ok(target_metadata) => {
            if target_metadata.is_dir() {
                if replace {
                    bail!("the managed Codex credential target is not a file");
                }
                fs::remove_dir_all(target)
                    .with_context(|| format!("failed to remove `{}`", target.display()))?;
                true
            } else if replace || source_metadata.len() != target_metadata.len() {
                true
            } else {
                match (
                    source_metadata.modified().ok(),
                    target_metadata.modified().ok(),
                ) {
                    (Some(source_modified), Some(target_modified)) => {
                        source_modified > target_modified
                    }
                    _ => false,
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read `{}`", target.display()));
        }
    };

    if !should_copy {
        return Ok(());
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }

    fs::copy(source, target).with_context(|| {
        format!(
            "failed to copy `{}` to `{}`",
            source.display(),
            target.display()
        )
    })?;
    fs::set_permissions(target, source_metadata.permissions())
        .with_context(|| format!("failed to update permissions on `{}`", target.display()))?;
    Ok(())
}

pub(crate) fn managed_codex_home_has_grant(home: &FsPath) -> Result<bool> {
    match fs::metadata(home.join("auth.json")) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => bail!("the managed Codex credential entry is not a file"),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// A configured standalone home may be the same directory even if neither
/// side has been created yet. Resolve existing parents as well as full paths.
fn resolve_codex_home_path(path: &FsPath) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    match fs::canonicalize(&path) {
        Ok(canonical) => Ok(canonical),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(&path) {
                Ok(_) => return Err(err.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let parent = path.parent().ok_or(err)?;
            Ok(resolve_codex_home_path(parent)?
                .join(path.file_name().context("missing home name")?))
        }
        Err(err) => Err(err.into()),
    }
}

const ACCOUNT_HOME_RESOLUTION_ERROR: &str =
    "TermAl could not resolve its Codex account homes. Check CODEX_HOME and retry.";

fn codex_entry_is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

pub(crate) fn validate_managed_codex_home_path(path: &FsPath) -> Result<(), &'static str> {
    let path = std::path::absolute(path).map_err(|_| ACCOUNT_HOME_RESOLUTION_ERROR)?;
    // Check from the root down so we never mistake a missing descendant
    // behind a dangling link for an ordinary uncreated directory.
    let ancestry: Vec<_> = path.ancestors().collect();
    for component in ancestry.into_iter().rev() {
        match fs::symlink_metadata(component) {
            Ok(metadata) if codex_entry_is_reparse_point(&metadata) => {
                return Err("A managed Codex home traverses a link. Use a separate directory.");
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(ACCOUNT_HOME_RESOLUTION_ERROR),
        }
    }
    for (name, linked_error) in [
        (
            "auth.json",
            "A managed Codex credential entry is linked. Use a separate regular file for each Codex home.",
        ),
        (
            "config.toml",
            "A managed Codex config entry is linked. Use a separate regular file for each Codex home.",
        ),
    ] {
        let file = path.join(name);
        match fs::symlink_metadata(&file) {
            Ok(metadata)
                if codex_credential_is_linked(&file, &metadata)
                    .map_err(|_| ACCOUNT_HOME_RESOLUTION_ERROR)? =>
            {
                return Err(linked_error);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(ACCOUNT_HOME_RESOLUTION_ERROR),
        }
    }
    Ok(())
}

fn same_codex_path(first: &FsPath, second: &FsPath) -> bool {
    first == second
        || cfg!(windows)
            && first
                .to_string_lossy()
                .eq_ignore_ascii_case(&second.to_string_lossy())
}

pub(crate) fn validate_managed_codex_homes(
    standalone: &FsPath,
    managed: impl IntoIterator<Item = PathBuf>,
) -> Result<(), &'static str> {
    let resolve_error = ACCOUNT_HOME_RESOLUTION_ERROR;
    let standalone = resolve_codex_home_path(standalone).map_err(|_| {
        "TermAl could not resolve the standalone Codex home. Repair any dangling CODEX_HOME link and retry."
    })?;
    let standalone_file = standalone.join("auth.json");
    let standalone_link_target = match fs::symlink_metadata(&standalone_file) {
        Ok(metadata) if codex_entry_is_reparse_point(&metadata) => Some(
            fs::canonicalize(&standalone_file).map_err(|_| {
                "The standalone Codex credential link could not be resolved. Repair it before changing accounts."
            })?,
        ),
        Ok(_) => None,
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(resolve_error),
    };
    let mut homes = vec![standalone];
    for path in managed {
        validate_managed_codex_home_path(&path)?;
        let home = resolve_codex_home_path(&path).map_err(|_| resolve_error)?;
        if homes
            .iter()
            .any(|existing| same_codex_path(existing, &home))
        {
            return Err(
                "Standalone and managed Codex homes must be separate. Set CODEX_HOME outside TermAl's managed profile homes.",
            );
        }
        if standalone_link_target
            .as_deref()
            .is_some_and(|target| same_codex_path(target, &home.join("auth.json")))
        {
            return Err(
                "The standalone Codex credential entry points into a managed home. Use a separate credential file.",
            );
        }
        homes.push(home);
    }
    Ok(())
}

#[cfg(unix)]
fn codex_credential_is_linked(_path: &FsPath, metadata: &fs::Metadata) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.is_symlink() || (metadata.is_file() && metadata.nlink() > 1))
}

#[cfg(windows)]
fn codex_credential_is_linked(path: &FsPath, metadata: &fs::Metadata) -> Result<bool> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    if codex_entry_is_reparse_point(metadata) {
        return Ok(true);
    }
    if !metadata.is_file() {
        return Ok(false);
    }
    // A zero-access handle exposes link metadata without reading any bytes.
    let handle = fs::OpenOptions::new().access_mode(0).open(path)?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: handle and information remain live for the call.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut information) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(information.nNumberOfLinks > 1)
}

/// The canonical file is authoritative only after a TermAl browser login.
/// Callers hold the account reservation while reconciling each idle home.
pub(crate) fn reconcile_managed_codex_home(
    canonical_home: &FsPath,
    sibling_home: &FsPath,
    signed_in: bool,
) -> Result<()> {
    let target = sibling_home.join("auth.json");
    if signed_in {
        let source = canonical_home.join("auth.json");
        let metadata = fs::metadata(&source)?;
        if !metadata.is_file() {
            bail!("the canonical Codex credential file is unavailable");
        }
        sync_codex_home_file(&source, &target, &metadata, true)
    } else {
        match fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}
