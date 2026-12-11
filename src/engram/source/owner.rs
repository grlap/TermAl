// The configured program supplies Engram's complete source_id for a requested root.
use crate::api::run_blocking_api;
use crate::engram::host_adapter::{EngramProjectSettings, engram_project_for_session_locked};
use crate::engram::host_adapter::{engram_host_workdir, resolve_engram_source_program};
use crate::engram::source::command::{
    ENGRAM_SOURCE_COMMAND_BUDGET, ENGRAM_SOURCE_JSON_LIMIT, EngramSourceObservation,
    EngramSourcePhasePlan, engram_source_before_deadline, engram_source_command_args,
    engram_source_issue_now, parse_engram_source_observation,
};
use crate::engram::source::id::EngramSourceId;
use crate::host_reads::bounded_read::{
    BoundedReadCommand, run_engram_bounded_read_command_with_stderr_limit,
};
use crate::output::encoding::Json;
use crate::paths::normalize_user_facing_path;
use crate::state::{AppState, StateInner};
use crate::turns::{EngramHostSettings, LOCAL_REMOTE_ID};
use crate::wire::{ApiError, ApiErrorKind};
use anyhow::{Context, Result, bail};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock};
static ENGRAM_SOURCE_OWNER_PERMITS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));

const ENGRAM_SOURCE_WARNING_LIMIT: usize = 256 * 1024;

// Only the source command's producer-owned, complete slow-warning lines are
// diagnostics. They never replace its exit status, or envelope.
fn engram_source_warning_diagnostic(output: &std::process::Output) -> Result<&str> {
    if output.stderr.is_empty() {
        return Ok("");
    }
    if !output.status.success() || output.stderr.len() > ENGRAM_SOURCE_WARNING_LIMIT {
        bail!("Engram source stderr is unsupported or oversized");
    }
    let text = std::str::from_utf8(&output.stderr).context("Engram source stderr is not UTF-8")?;
    let lines = text
        .strip_suffix('\n')
        .context("Engram source stderr has an incomplete warning")?;
    for line in lines.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let rest = [
            "warning: source observation is still running after 10 seconds; attempt=",
            "warning: local Git query is still running after 10 seconds; attempt=",
        ]
        .into_iter()
        .find_map(|prefix| line.strip_prefix(prefix));
        let valid = rest
            .and_then(|rest| rest.split_once("; elapsed_ms="))
            .and_then(|(attempt, elapsed)| {
                attempt
                    .split_once('/')
                    .map(|(pid, counter)| [pid, counter, elapsed])
            })
            .is_some_and(|numbers| {
                numbers.iter().all(|value| {
                    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
                })
            });
        if !valid {
            bail!("Engram source stderr contains an unsupported warning");
        }
    }
    Ok(text)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", from = "SourceOwnerMetadataWire")]
pub(crate) struct EngramSourceOwnerPin {
    pub(crate) binary_path: String,
    pub(crate) source_version: u32,
}

// Requests and persisted runs from older launchers also contain these two
// fields. Decode their shape without using them to compare source observations.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
pub(crate) enum SourceOwnerMetadataWire {
    Current {
        binary_path: String,
        source_version: u32,
    },
    Legacy {
        binary_path: String,
        source_version: u32,
        #[serde(rename = "sha256")]
        historical_digest: Value,
        #[serde(rename = "binaryVersion")]
        historical_version: Value,
    },
}

impl SourceOwnerMetadataWire {
    pub(crate) fn selection(&self) -> (&str, u32) {
        match self {
            Self::Current {
                binary_path,
                source_version,
            }
            | Self::Legacy {
                binary_path,
                source_version,
                ..
            } => (binary_path, *source_version),
        }
    }
}

impl From<EngramSourceOwnerPin> for SourceOwnerMetadataWire {
    fn from(pin: EngramSourceOwnerPin) -> Self {
        Self::Current {
            binary_path: pin.binary_path,
            source_version: pin.source_version,
        }
    }
}

impl From<SourceOwnerMetadataWire> for EngramSourceOwnerPin {
    fn from(wire: SourceOwnerMetadataWire) -> Self {
        let (binary_path, source_version) = match wire {
            SourceOwnerMetadataWire::Current {
                binary_path,
                source_version,
            }
            | SourceOwnerMetadataWire::Legacy {
                binary_path,
                source_version,
                ..
            } => (binary_path, source_version),
        };
        Self {
            binary_path,
            source_version,
        }
    }
}

impl EngramSourceOwnerPin {
    #[cfg(test)]
    pub(crate) fn selection(&self) -> (&str, u32) {
        (&self.binary_path, self.source_version)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.binary_path.len() > 4096
            || self.binary_path.chars().any(char::is_control)
            || !FsPath::new(&self.binary_path).is_absolute()
            || self.source_version != 1
        {
            bail!("Engram source owner pin is malformed or unsupported");
        }
        Ok(())
    }
}

pub(crate) fn test_run_request_source_owner(
    request: &Value,
) -> Result<Option<EngramSourceOwnerPin>, ApiError> {
    request
        .get("sourceOwner")
        .map(|value| {
            let pin: EngramSourceOwnerPin = serde_json::from_value(value.clone())
                .map_err(|_| ApiError::bad_request("test run source owner pin is malformed"))?;
            pin.validate().map_err(|_| {
                ApiError::bad_request("test run source owner pin is malformed or unsupported")
            })?;
            Ok(pin)
        })
        .transpose()
}

pub(crate) fn engram_source_binary(
    configured: &FsPath,
    deadline: std::time::Instant,
) -> Result<PathBuf> {
    engram_source_before_deadline(deadline)?;
    if !configured.is_absolute() {
        bail!(
            "Engram source owner requires an explicitly configured absolute binaryPath; PATH lookup is refused"
        );
    }
    let binary =
        fs::canonicalize(configured).context("Engram source owner executable is unavailable")?;
    if !binary.is_file() {
        bail!("Engram source owner executable is not a file");
    }
    // Only configured native programs may run on the host.
    #[cfg(windows)]
    if !binary
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        bail!("Engram source owner requires a native executable");
    }
    #[cfg(unix)]
    {
        let mut header = [0u8; 4];
        let mut file = fs::File::open(&binary)?;
        std::io::Read::read_exact(&mut file, &mut header)
            .context("Engram source owner native executable header is unavailable")?;
        if !engram_source_native_header(&header) {
            bail!(
                "Engram source owner requires a native ELF or Mach-O executable; interpreter scripts are refused"
            );
        }
    }
    engram_source_before_deadline(deadline)?;
    Ok(binary)
}

#[cfg(any(unix, test))]
pub(crate) fn engram_source_native_header(header: &[u8; 4]) -> bool {
    matches!(
        *header,
        [0x7f, b'E', b'L', b'F']
            | [0xfe, 0xed, 0xfa, 0xce]
            | [0xce, 0xfa, 0xed, 0xfe]
            | [0xfe, 0xed, 0xfa, 0xcf]
            | [0xcf, 0xfa, 0xed, 0xfe]
            | [0xca, 0xfe, 0xba, 0xbe]
            | [0xbe, 0xba, 0xfe, 0xca]
            | [0xca, 0xfe, 0xba, 0xbf]
            | [0xbf, 0xba, 0xfe, 0xca]
    )
}

pub(crate) fn engram_source_owner_run(
    binary: &FsPath,
    cwd: &FsPath,
    args: &[String],
    deadline: std::time::Instant,
    limit: usize,
) -> Result<std::process::Output> {
    engram_source_before_deadline(deadline)?;
    let mut command = BoundedReadCommand::new(binary);
    command.current_dir(cwd).args(args);
    // Source opens no store. It owns Git isolation; inherited Git selectors
    // must not redirect even its initial repository discovery.
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(key);
        }
    }
    run_engram_bounded_read_command_with_stderr_limit(
        &mut command,
        deadline,
        limit,
        "source observation",
        Some(ENGRAM_SOURCE_WARNING_LIMIT),
    )
}

pub(crate) fn engram_source_owner_metadata_with(
    configured: &FsPath,
    root: &FsPath,
    cwd: &FsPath,
    deadline: impl Into<EngramSourcePhasePlan>,
    run: impl FnMut(
        &FsPath,
        &FsPath,
        &[String],
        std::time::Instant,
        usize,
    ) -> Result<std::process::Output>,
) -> Result<EngramSourceOwnerPin> {
    engram_source_owner_observe_with(configured, root, cwd, deadline, run).map(|(pin, _)| pin)
}

// Bootstrap and the first measurement share this actual observation. Metadata-only
// callers discard its verdict; a caller measuring now consumes it without a
// second source invocation. It is never evidence for a later capture or root.
pub(crate) fn engram_source_owner_observe_with(
    configured: &FsPath,
    root: &FsPath,
    cwd: &FsPath,
    deadline: impl Into<EngramSourcePhasePlan>,
    run: impl FnMut(
        &FsPath,
        &FsPath,
        &[String],
        std::time::Instant,
        usize,
    ) -> Result<std::process::Output>,
) -> Result<(EngramSourceOwnerPin, EngramSourceObservation)> {
    engram_source_owner_observe_with_clock(
        configured,
        root,
        cwd,
        deadline.into(),
        run,
        engram_source_issue_now,
    )
}

pub(crate) fn engram_source_owner_observe_with_clock(
    configured: &FsPath,
    root: &FsPath,
    cwd: &FsPath,
    plan: EngramSourcePhasePlan,
    mut run: impl FnMut(
        &FsPath,
        &FsPath,
        &[String],
        std::time::Instant,
        usize,
    ) -> Result<std::process::Output>,
    now: impl Fn() -> std::time::Instant,
) -> Result<(EngramSourceOwnerPin, EngramSourceObservation)> {
    plan.check()?;
    let deadline = plan.probe_deadline;
    let binary = resolve_engram_source_program(configured, root, deadline)?;
    let root = fs::canonicalize(root).context("Engram source owner project root is unavailable")?;
    let deadline = plan.source_deadline_at(now())?;
    let args = engram_source_command_args(&root, deadline)?;
    let output = run(&binary, cwd, &args, deadline, ENGRAM_SOURCE_JSON_LIMIT + 1)?;
    let diagnostic = engram_source_warning_diagnostic(&output)?;
    // Only an actual validated source envelope establishes sourceVersion.
    // A well-formed unavailable result establishes the schema too, but cannot
    // supply a complete source identity.
    let observed =
        parse_engram_source_observation(&output.stdout, output.status.code(), &root, deadline)?;
    let pin = EngramSourceOwnerPin {
        binary_path: normalize_user_facing_path(&binary)
            .to_str()
            .context("Engram source owner executable path is not UTF-8")?
            .to_owned(),
        source_version: observed.version,
    };
    pin.validate()?;
    engram_source_before_deadline(deadline)?;
    if !diagnostic.is_empty() {
        eprint!("{diagnostic}");
    }
    Ok((pin, observed))
}

// The caller owns source-root/claim/store authority and retains the same pin
// between captures. This function returns the entire owner value, including
// local changes; it imposes no clean-commit policy on future consumers.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn engram_source_id_until(
    pin: &EngramSourceOwnerPin,
    root: &FsPath,
    deadline: impl Into<EngramSourcePhasePlan>,
) -> Result<EngramSourceId> {
    engram_source_id_with(pin, root, deadline, engram_source_owner_run)
}

pub(crate) fn engram_source_id_with(
    pin: &EngramSourceOwnerPin,
    root: &FsPath,
    deadline: impl Into<EngramSourcePhasePlan>,
    mut run: impl FnMut(
        &FsPath,
        &FsPath,
        &[String],
        std::time::Instant,
        usize,
    ) -> Result<std::process::Output>,
) -> Result<EngramSourceId> {
    let plan = deadline.into();
    engram_source_observation_with(pin, root, plan, &mut run)?
        .into_source_id(plan.completion_deadline)
}

pub(crate) fn engram_source_observation_with(
    pin: &EngramSourceOwnerPin,
    root: &FsPath,
    deadline: impl Into<EngramSourcePhasePlan>,
    mut run: impl FnMut(
        &FsPath,
        &FsPath,
        &[String],
        std::time::Instant,
        usize,
    ) -> Result<std::process::Output>,
) -> Result<EngramSourceObservation> {
    let plan = deadline.into();
    plan.check()?;
    pin.validate()?;
    let binary = engram_source_binary(
        FsPath::new(&pin.binary_path),
        plan.source_admission_deadline,
    )?;
    if normalize_user_facing_path(&binary) != FsPath::new(&pin.binary_path) {
        bail!("configured Engram source program path was redirected");
    }
    let root = fs::canonicalize(root).context("Engram source root is unavailable")?;
    let deadline = plan.source_deadline_at(engram_source_issue_now())?;
    let args = engram_source_command_args(&root, deadline)?;
    let output = run(
        &binary,
        &root,
        &args,
        deadline,
        ENGRAM_SOURCE_JSON_LIMIT + 1,
    )?;
    engram_source_before_deadline(deadline)?;
    let diagnostic = engram_source_warning_diagnostic(&output)?;
    let observed =
        parse_engram_source_observation(&output.stdout, output.status.code(), &root, deadline)?;
    if !diagnostic.is_empty() {
        eprint!("{diagnostic}");
    }
    Ok(observed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramSourceOwnerAuthority {
    pub(crate) project_id: String,
    pub(crate) project_root: String,
    pub(crate) settings: EngramProjectSettings,
    pub(crate) host_settings: EngramHostSettings,
    session_generation: u64,
    pub(crate) native_creation_id: String,
}

pub(crate) fn engram_source_owner_authority_locked(
    inner: &StateInner,
    session: &str,
) -> Result<EngramSourceOwnerAuthority, ApiError> {
    if AppState::engram_session_has_child_binding_shape_locked(inner, session) {
        return Err(ApiError::conflict(
            "source owner metadata requires a native local root session",
        ));
    }
    let index = inner
        .find_session_index(session)
        .ok_or_else(|| ApiError::not_found("source owner session is unavailable"))?;
    let record = &inner.sessions[index];
    if record.hidden || !record.is_local_session() {
        return Err(ApiError::conflict(
            "source owner metadata requires a visible native local root session",
        ));
    }
    let project = engram_project_for_session_locked(inner, session)
        .filter(|project| project.remote_id == LOCAL_REMOTE_ID)
        .ok_or_else(|| ApiError::conflict("source owner session has no local project"))?;
    let settings = project
        .engram
        .clone()
        .ok_or_else(engram_source_owner_unconfigured)?;
    Ok(EngramSourceOwnerAuthority {
        project_id: project.id.clone(),
        project_root: project.root_path.clone(),
        settings,
        host_settings: inner.preferences.engram.clone(),
        session_generation: record.active_turn_generation,
        native_creation_id: record.federation_native_creation_id.clone(),
    })
}

/// The refusal for a project with no Engram binaryPath, typed so the launcher
/// can name its own remedy instead of a retry.
pub(crate) fn engram_source_owner_unconfigured() -> ApiError {
    ApiError::conflict("Engram source owner binaryPath is not configured for this project")
        .with_kind(ApiErrorKind::EngramSourceOwnerUnconfigured)
}

/// Test-run registration refuses an unconfigured project with its earlier,
/// untyped reply: the code belongs to the source-owner metadata GET alone.
pub(crate) fn engram_source_owner_registration_refusal(mut error: ApiError) -> ApiError {
    if error.kind == Some(ApiErrorKind::EngramSourceOwnerUnconfigured) {
        error.kind = None;
    }
    error
}

pub(crate) fn engram_source_owner_error(error: anyhow::Error) -> ApiError {
    let reason: String = error
        .to_string()
        .chars()
        .take(512)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect();
    ApiError::conflict(format!("source owner unavailable: {reason}"))
}

impl AppState {
    pub(crate) fn source_owner_metadata_until(
        &self,
        session: &str,
        deadline: impl Into<EngramSourcePhasePlan>,
    ) -> Result<EngramSourceOwnerPin, ApiError> {
        self.source_owner_metadata_with(session, deadline, engram_source_owner_run)
    }

    pub(crate) fn source_owner_metadata_with(
        &self,
        session: &str,
        deadline: impl Into<EngramSourcePhasePlan>,
        run: impl FnMut(
            &FsPath,
            &FsPath,
            &[String],
            std::time::Instant,
            usize,
        ) -> Result<std::process::Output>,
    ) -> Result<EngramSourceOwnerPin, ApiError> {
        self.source_owner_metadata_snapshot_with(session, deadline, run)
            .map(|(pin, _)| pin)
    }

    pub(crate) fn source_owner_metadata_snapshot_with(
        &self,
        session: &str,
        deadline: impl Into<EngramSourcePhasePlan>,
        run: impl FnMut(
            &FsPath,
            &FsPath,
            &[String],
            std::time::Instant,
            usize,
        ) -> Result<std::process::Output>,
    ) -> Result<(EngramSourceOwnerPin, EngramSourceOwnerAuthority), ApiError> {
        let plan = deadline.into();
        plan.check().map_err(engram_source_owner_error)?;
        let authority = engram_source_owner_authority_locked(
            &self.inner.lock().expect("state mutex poisoned"),
            session,
        )?;
        let configured = authority
            .settings
            .binary_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .ok_or_else(engram_source_owner_unconfigured)?;
        let cwd = engram_host_workdir(self.persistence_path.as_ref())
            .map_err(|error| engram_source_owner_error(error.into()))?;
        let pin = engram_source_owner_metadata_with(
            FsPath::new(configured),
            FsPath::new(&authority.project_root),
            &cwd,
            plan,
            run,
        )
        .map_err(engram_source_owner_error)?;
        let current = engram_source_owner_authority_locked(
            &self.inner.lock().expect("state mutex poisoned"),
            session,
        )?;
        if current != authority {
            return Err(ApiError::conflict(
                "source owner session or project configuration changed during probing",
            ));
        }
        engram_source_before_deadline(plan.completion_deadline)
            .map_err(engram_source_owner_error)?;
        Ok((pin, authority))
    }
}

pub(crate) async fn get_session_source_owner(
    State(state): State<AppState>,
    AxumPath(session): AxumPath<String>,
    request: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let launch_admission = parts
        .headers
        .get("x-termal-launch-admission")
        .is_some_and(|value| value == "1");
    let process_header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty() && v.len() <= 256)
            .map(str::to_owned)
    };
    let process =
        process_header("x-termal-codex-thread").zip(process_header("x-termal-codex-call"));
    if parts.uri.query().is_some() || axum::body::to_bytes(body, 0).await.is_err() {
        return Err(ApiError::bad_request(
            "source owner metadata accepts no query or body parameters",
        ));
    }
    let _permit = ENGRAM_SOURCE_OWNER_PERMITS
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::from_status(StatusCode::TOO_MANY_REQUESTS, "source owner probe busy")
        })?;
    let deadline =
        EngramSourcePhasePlan::from(std::time::Instant::now() + ENGRAM_SOURCE_COMMAND_BUDGET);
    let stamp = if launch_admission {
        state
            .codex_launch_stamp_for_process(&session, process)
            .await?
    } else {
        None
    };
    run_blocking_api(move || {
        let _permit = _permit;
        let pin = state.source_owner_metadata_until(&session, deadline)?;
        let mut response = Json(pin).into_response();
        if let Some(stamp) = stamp {
            response.headers_mut().insert(
                "x-termal-typed-launch",
                stamp.to_string().parse().expect("UUID header is valid"),
            );
        }
        Ok(response)
    })
    .await
}
