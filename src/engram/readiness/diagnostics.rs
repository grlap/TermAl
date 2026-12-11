// Scoped project readiness and explicit Full Audit, separated from session::crud
// and engram::host_adapter. Owns receipt admission and diagnostic routes, not
// settings persistence, runtime revocation, or Engram store repair.

use crate::api::run_blocking_api;
use crate::engram::host_adapter::ENGRAM_STORE_TRANSIENT_CODES;
use crate::engram::host_adapter::{
    ENGRAM_ENABLEMENT_DOCTOR_TIMEOUT, ENGRAM_MIN_CALL_TIMEOUT, EngramAuthorityStoreKey,
    EngramDoctorControl, EngramProjectSettings, run_engram_diagnostic_within,
    validate_engram_project_connection_paths,
};
#[cfg(test)]
use crate::engram::readiness::test_seam::staged_test_engram_readiness_output;
use crate::output::encoding::Json;
use crate::paths::normalize_user_facing_path;
use crate::state::AppState;
use crate::turns::{EngramHostSettings, LOCAL_REMOTE_ID};
use crate::wire::{ApiError, Project};
use crate::work_visualizer::work_database_path;
use anyhow::Result;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

/// The readiness process budget (Verify, enable on Save), and the one
/// wall-clock budget all absence probes of a Save share. A slow healthy
/// process is diagnosed after ten seconds and retains its minute to finish.
pub(crate) const ENGRAM_READINESS_TIMEOUT: Duration = ENGRAM_MIN_CALL_TIMEOUT;
pub(crate) const ENGRAM_DIAGNOSTIC_DECLARATION_LIMIT: usize = 4096;
pub(crate) const ENGRAM_DIAGNOSTIC_TEXT_LIMIT: usize = 4096;
pub(crate) const ENGRAM_DIAGNOSTIC_REPORT_LIMIT: usize = 16 * 1024;

// Transport capture has a larger budget. Only bounded text previews cross the
// API boundary; these are not redacted, and omitted output is not logged.
pub(crate) fn engram_diagnostic_preview(bytes: &[u8], limit: usize) -> (String, bool) {
    let mut end = bytes.len().min(limit);
    if let Err(error) = std::str::from_utf8(&bytes[..end])
        && error.error_len().is_none()
    {
        end = error.valid_up_to();
    }
    let mut text = String::from_utf8_lossy(&bytes[..end]).into_owned();
    let truncated = end < bytes.len() || text.len() > limit;
    if text.len() > limit {
        let mut boundary = limit;
        while !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        text.truncate(boundary);
    }
    (text, truncated)
}

pub(crate) fn engram_diagnostic_excerpt(bytes: &[u8]) -> String {
    const SUFFIX: &str = "\n[truncated]";
    let (mut text, truncated) =
        engram_diagnostic_preview(bytes, ENGRAM_DIAGNOSTIC_TEXT_LIMIT - SUFFIX.len());
    if truncated {
        text.push_str(SUFFIX);
    }
    text
}

pub(crate) fn read_engram_diagnostic_declaration(marker: &FsPath) -> Result<String, ApiError> {
    let read_error =
        |error| ApiError::bad_request(format!("Cannot read Engram declaration: {error}"));
    let validate_metadata = |metadata: fs::Metadata| {
        if !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > ENGRAM_DIAGNOSTIC_DECLARATION_LIMIT as u64
        {
            return Err(ApiError::bad_request(
                "Engram declaration must be a non-empty regular file of at most 4096 bytes",
            ));
        }
        Ok(())
    };
    // Reject special files before opening, then check the opened file as well.
    validate_metadata(fs::metadata(marker).map_err(read_error)?)?;
    let file = fs::File::open(marker).map_err(read_error)?;
    validate_metadata(file.metadata().map_err(read_error)?)?;
    read_engram_diagnostic_declaration_contents(file)
}

pub(crate) fn read_engram_diagnostic_declaration_contents(
    reader: impl io::Read,
) -> Result<String, ApiError> {
    // Metadata is only a preflight: the file may grow before or during the read.
    // One extra byte distinguishes the maximum valid size from oversized input.
    let mut declaration = String::new();
    io::Read::read_to_string(
        &mut io::Read::take(reader, (ENGRAM_DIAGNOSTIC_DECLARATION_LIMIT + 1) as u64),
        &mut declaration,
    )
    .map_err(|error| ApiError::bad_request(format!("Cannot read Engram declaration: {error}")))?;
    if declaration.len() > ENGRAM_DIAGNOSTIC_DECLARATION_LIMIT || declaration.trim().is_empty() {
        return Err(ApiError::bad_request(
            "Engram declaration must be non-empty and at most 4096 bytes",
        ));
    }
    Ok(declaration)
}

#[derive(Deserialize)]
pub(crate) struct EngramReadinessReceipt {
    pub(crate) schema_version: u32,
    pub(crate) scope: String,
    pub(crate) ready: bool,
    pub(crate) full_audit: String,
    pub(crate) mutation_enabled: bool,
    pub(crate) project_id: String,
    pub(crate) database: PathBuf,
    pub(crate) work_schema_version: u64,
    pub(crate) host_path_policy: EngramReadinessPathPolicy,
    #[serde(default, rename = "control")]
    pub(crate) observation_policy: Option<EngramDoctorControl>,
}

#[derive(Deserialize)]
pub(crate) struct EngramReadinessPathPolicy {
    pub(crate) stored: Option<String>,
    pub(crate) resolved: Option<String>,
    pub(crate) status: String,
}

pub(crate) struct EngramReadinessStoreRefusal {
    pub(crate) code: &'static str,
    pub(crate) refusal_kind: Option<&'static str>,
    pub(crate) project_id: String,
    pub(crate) database: Option<PathBuf>,
}

// Refusal identity is private to the readiness caller. The diagnostic HTTP
// routes keep returning the same status and bounded diagnostic text.
pub(crate) struct EngramReadinessFailure {
    pub(crate) error: ApiError,
    pub(crate) refusal: Option<EngramReadinessStoreRefusal>,
}

impl From<ApiError> for EngramReadinessFailure {
    fn from(error: ApiError) -> Self {
        Self {
            error,
            refusal: None,
        }
    }
}

pub(crate) fn run_engram_readiness(
    binary: &FsPath,
    marker: &FsPath,
    home: &FsPath,
    root: &FsPath,
    host_workdir: &FsPath,
) -> Result<EngramReadinessReceipt, ApiError> {
    run_engram_readiness_within(
        binary,
        marker,
        home,
        root,
        ENGRAM_READINESS_TIMEOUT,
        host_workdir,
    )
    .map_err(|failure| failure.error)
}

pub(crate) fn run_engram_readiness_within(
    binary: &FsPath,
    marker: &FsPath,
    home: &FsPath,
    root: &FsPath,
    timeout: Duration,
    host_workdir: &FsPath,
) -> Result<EngramReadinessReceipt, EngramReadinessFailure> {
    let declaration = read_engram_diagnostic_declaration(marker)?;
    // Test seam: for a home staged with the readiness seam (test_seam.rs) the
    // output is built in-process, with no launch. A staged output still passes
    // through every check below.
    #[cfg(test)]
    let staged = staged_test_engram_readiness_output(marker, home);
    #[cfg(not(test))]
    let staged: Option<Result<std::process::Output, ApiError>> = None;
    let output = match staged {
        Some(output) => output?,
        None => run_engram_diagnostic_within(
            binary,
            marker,
            home,
            root,
            "readiness",
            timeout.min(ENGRAM_READINESS_TIMEOUT),
            host_workdir,
        )?,
    };
    if read_engram_diagnostic_declaration(marker).ok().as_ref() != Some(&declaration) {
        return Err(ApiError::conflict(
            "Engram declaration changed during readiness; verify again",
        )
        .into());
    }
    if !output.status.success() {
        let error = ApiError::bad_request(format!(
            "Engram readiness unavailable or refused ({}); no Full Audit fallback: {} {}",
            output.status,
            engram_diagnostic_excerpt(&output.stdout),
            engram_diagnostic_excerpt(&output.stderr),
        ));
        let refusal = if output.status.code() == Some(1) {
            engram_readiness_store_refusal(&output.stdout)
        } else {
            None
        };
        return Err(EngramReadinessFailure { error, refusal });
    }
    if output.stdout.len() > ENGRAM_DIAGNOSTIC_REPORT_LIMIT {
        return Err(
            ApiError::bad_request(
                "Engram readiness receipt exceeds the 16384-byte admission limit; no Full Audit fallback",
            )
            .into(),
        );
    }
    serde_json::from_slice(&output.stdout).map_err(|error| ApiError::bad_request(format!(
        "Engram readiness returned an unsupported or invalid receipt: {}; update the binary, no Full Audit fallback",
        engram_diagnostic_excerpt(error.to_string().as_bytes()),
    )).into())
}

// Read refusal fields only from the bounded v1 envelope. Diagnostic prose,
// malformed output and unrecognized phases cannot grant retries.
pub(crate) fn engram_readiness_store_refusal(bytes: &[u8]) -> Option<EngramReadinessStoreRefusal> {
    if bytes.len() > ENGRAM_DIAGNOSTIC_REPORT_LIMIT {
        return None;
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    if value["schema_version"] != 1
        || value["scope"] != "readiness"
        || value["ready"] != false
        || value["mutation_enabled"] != false
        || value["full_audit"] != "not_run"
    {
        return None;
    }
    let phase = value["phase"].as_str();
    let (code, refusal_kind) = if value["code"] == "store_open_refused" {
        let kind = match (phase?, value["kind"].as_str()?) {
            ("open", "busy") => "busy",
            ("open" | "path", "io") => "io",
            _ => return None,
        };
        ("store_open_refused", Some(kind))
    } else if phase == Some("open") {
        let code = ENGRAM_STORE_TRANSIENT_CODES
            .iter()
            .copied()
            .find(|code| Some(*code) == value["code"].as_str())?;
        (code, None)
    } else {
        return None;
    };
    let database = match (code, phase, value.get("database")?) {
        ("store_open_refused", Some("path"), Value::Null) => None,
        (_, Some("path"), _) => return None,
        (_, _, Value::String(path)) if !path.is_empty() => Some(PathBuf::from(path)),
        _ => return None,
    };
    let project_id = value["project_id"].as_str()?.to_owned();
    Some(EngramReadinessStoreRefusal {
        code,
        refusal_kind,
        project_id,
        database,
    })
}

// Re-read routing after the process returns; the command's assertion alone is
// not authority to bind a different project or a different selected store.
pub(crate) fn validate_engram_diagnostic_identity(
    project_id: &str,
    database: &FsPath,
    marker: &FsPath,
    home: &FsPath,
) -> Result<EngramAuthorityStoreKey, ApiError> {
    let declaration = read_engram_diagnostic_declaration(marker)?;
    if project_id.trim().is_empty() || declaration.trim() != project_id {
        return Err(ApiError::bad_request(
            "Engram diagnostic project identity does not match the declaration",
        ));
    }
    if !database.is_absolute() {
        return Err(ApiError::bad_request(
            "Engram diagnostic database must be absolute",
        ));
    }
    let expected = fs::canonicalize(work_database_path(home, project_id)).map_err(|error| {
        ApiError::bad_request(format!("Expected Engram database is unavailable: {error}"))
    })?;
    // Engram readiness and doctor already emit fs::canonicalize(database), with
    // Windows verbatim prefixes stripped (producer canonical_database_path).
    // Preserve that receipt contract rather than admitting arbitrary aliases.
    if normalize_user_facing_path(database) != normalize_user_facing_path(&expected) {
        return Err(ApiError::bad_request(
            "Engram diagnostic database does not match the selected project/home",
        ));
    }
    Ok(EngramAuthorityStoreKey {
        project_id: project_id.to_owned(),
        database_path: normalize_user_facing_path(&expected),
    })
}

pub(crate) fn validate_engram_readiness(
    receipt: &EngramReadinessReceipt,
    marker: &FsPath,
    home: &FsPath,
) -> Result<EngramAuthorityStoreKey, ApiError> {
    if receipt.schema_version != 1
        || receipt.scope != "readiness"
        || !receipt.ready
        || receipt.full_audit != "not_run"
        || receipt.mutation_enabled
        || receipt.work_schema_version == 0
    {
        return Err(ApiError::bad_request(
            "Engram readiness is not an admitted read-only v1 receipt",
        ));
    }
    let path = &receipt.host_path_policy;
    if path.status != "matched"
        || path.stored.as_ref().is_none_or(|s| s.is_empty())
        || path.stored != path.resolved
    {
        return Err(ApiError::bad_request(format!(
            "Engram host path policy is {}; resolved, matched identity is required (readiness does not bind or repair it)",
            engram_diagnostic_excerpt(path.status.as_bytes()),
        )));
    }
    validate_engram_diagnostic_identity(&receipt.project_id, &receipt.database, marker, home)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngramFullAuditResponse {
    pub(crate) healthy: bool,
    pub(crate) project_id: String,
    pub(crate) database: String,
    checked_at: String,
    pub(crate) elapsed_ms: u64,
    pub(crate) warnings: String,
    // A possibly incomplete JSON text preview, never an authoritative receipt.
    pub(crate) report_preview: String,
    pub(crate) report_truncated: bool,
}

impl AppState {
    pub(crate) fn validate_engram_diagnostic_snapshot(
        &self,
        project: &Project,
        host: &EngramHostSettings,
    ) -> Result<(), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let current = inner
            .find_project(&project.id)
            .ok_or_else(|| ApiError::not_found("project not found"))?;
        if current.root_path != project.root_path
            || current.remote_id != project.remote_id
            || current.engram != project.engram
            || inner.preferences.engram != *host
            || inner.engram_project_resets.contains(&project.id)
        {
            return Err(ApiError::conflict(
                "Engram settings changed during the diagnostic; run it again",
            ));
        }
        Ok(())
    }

    pub(crate) fn full_audit_project_engram(
        &self,
        project_id: &str,
    ) -> Result<EngramFullAuditResponse, ApiError> {
        let (project, host) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            (
                inner
                    .find_project(project_id)
                    .cloned()
                    .ok_or_else(|| ApiError::not_found("project not found"))?,
                inner.preferences.engram.clone(),
            )
        };
        if project.remote_id != LOCAL_REMOTE_ID {
            return Err(ApiError::bad_request(
                "Full Audit is available only for local projects",
            ));
        }
        self.validate_engram_diagnostic_snapshot(&project, &host)?;
        let settings = EngramProjectSettings {
            binary_path: Some(host.binary_path.clone()),
            home: Some(host.home.clone()),
            ..Default::default()
        };
        let (binary, marker, home) = validate_engram_project_connection_paths(&project, &settings)?;
        let declaration = read_engram_diagnostic_declaration(&marker)?;
        let expected_path = fs::canonicalize(work_database_path(&home, declaration.trim()))
            .map_err(|error| {
                ApiError::bad_request(format!(
                    "Full Audit requires an existing store (not initialized): {error}"
                ))
            })?;
        let expected = validate_engram_diagnostic_identity(
            declaration.trim(),
            &expected_path,
            &marker,
            &home,
        )?;
        let started = std::time::Instant::now();
        let output = run_engram_diagnostic_within(
            &binary,
            &marker,
            &home,
            FsPath::new(&project.root_path),
            "doctor",
            ENGRAM_ENABLEMENT_DOCTOR_TIMEOUT,
            &self.engram_host_launch_workdir(),
        )?;
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|error| {
                ApiError::bad_request(format!(
                    "Full Audit returned invalid JSON: {}; {}",
                    engram_diagnostic_excerpt(error.to_string().as_bytes()),
                    engram_diagnostic_excerpt(&output.stderr)
                ))
            })?;
        let reported_id = report
            .get("project_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_request("Full Audit did not return a project identity"))?;
        let database = report
            .get("database")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ApiError::bad_request("Full Audit did not return a database identity")
            })?;
        let healthy = report
            .get("healthy")
            .and_then(Value::as_bool)
            .ok_or_else(|| ApiError::bad_request("Full Audit did not return a health result"))?
            && output.status.success();
        let identity = validate_engram_diagnostic_identity(
            reported_id,
            FsPath::new(database),
            &marker,
            &home,
        )?;
        if identity != expected {
            return Err(ApiError::conflict(
                "Engram store identity changed during Full Audit",
            ));
        }
        self.validate_engram_diagnostic_snapshot(&project, &host)?;
        let (report_preview, report_truncated) =
            engram_diagnostic_preview(&output.stdout, ENGRAM_DIAGNOSTIC_REPORT_LIMIT);
        Ok(EngramFullAuditResponse {
            healthy,
            project_id: identity.project_id,
            database: identity.database_path.to_string_lossy().into_owned(),
            checked_at: chrono::Utc::now().to_rfc3339(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            warnings: engram_diagnostic_excerpt(&output.stderr).trim().to_owned(),
            report_preview,
            report_truncated,
        })
    }
}

// Long audits have their own nonwaiting slot, never consuming readiness slots.
#[derive(Clone)]
pub(crate) struct EngramAuditLimiter(pub(crate) Arc<tokio::sync::Semaphore>);

#[derive(Clone)]
pub(crate) struct EngramReadinessLimiter(pub(crate) Arc<tokio::sync::Semaphore>);

pub(crate) fn acquire_engram_readiness(
    limiter: EngramReadinessLimiter,
) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
    limiter.0.try_acquire_owned().map_err(|_| {
        ApiError::from_status(
            StatusCode::TOO_MANY_REQUESTS,
            "Engram readiness checks busy; retry after they finish",
        )
    })
}

pub(crate) async fn full_audit_project_engram(
    AxumPath(project_id): AxumPath<String>,
    State(state): State<AppState>,
    axum::Extension(limiter): axum::Extension<EngramAuditLimiter>,
    headers: axum::http::HeaderMap,
) -> Result<Json<EngramFullAuditResponse>, ApiError> {
    // Explicit browser intent, not authentication against privileged local code.
    if headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) != Some("same-origin")
        || headers
            .get("x-termal-operator-action")
            .and_then(|v| v.to_str().ok())
            != Some("engram-full-audit")
    {
        return Err(ApiError::from_status(
            StatusCode::FORBIDDEN,
            "Full Audit requires an explicit same-origin operator action",
        ));
    }
    let permit = limiter.0.try_acquire_owned().map_err(|_| {
        ApiError::from_status(
            StatusCode::TOO_MANY_REQUESTS,
            "Full Audit is already running; retry after it finishes",
        )
    })?;
    let result = run_blocking_api(move || {
        let _permit = permit;
        state.full_audit_project_engram(&project_id)
    })
    .await?;
    Ok(Json(result))
}
