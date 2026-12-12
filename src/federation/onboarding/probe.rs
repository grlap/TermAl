// Owns fixed local identity/platform measurements in an isolated probe session.
// Does not execute peer commands, install tools or operate user sessions. New O1
// probes reuse host_reads/bounded_read/process.rs for finite child ownership and reaping.

use crate::federation::image_identity::{
    FederationImageObservation, FederationProcessImage, capture_federation_process_image,
};
use crate::federation::link::FEDERATION_PROTOCOL_VERSION;
use crate::federation::onboarding::engram::{
    FederationEngramProbeCommand, run_federation_engram_probe,
};
use crate::federation::onboarding::protocol::FederationPlatformProbe;
use crate::federation::onboarding::record::FederationEngramOnboardingOutcome;
use crate::federation::registry::{FEDERATION_PROFILE_SCHEMA_VERSION, FederationExecutionProfile};
#[cfg(not(windows))]
use crate::host::command::Command;
use crate::host_reads::bounded_read::run_bounded_read_command;
#[cfg(windows)]
use crate::windows_native;
use crate::wire::ApiError;
use anyhow::Result;
use axum::http::StatusCode;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The budget of one isolated probe. Its deadline is set this far ahead when
/// the probe is requested, before its child is launched.
#[cfg(not(test))]
pub(crate) const FEDERATION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
// A busy host can hold a process start for longer than any budget. In tests
// the probe limit is the shared deadlock guard. No test waits for it to
// expire.
#[cfg(test)]
pub(crate) const FEDERATION_PROBE_TIMEOUT: Duration = crate::session::TEST_PHASE_DEADLOCK_GUARD;

#[derive(Clone)]
pub(crate) struct FederationOnboardingIo {
    pub(crate) profile: Arc<dyn Fn() -> Result<FederationExecutionProfile, ApiError> + Send + Sync>,
    pub(crate) image: Arc<dyn Fn() -> FederationImageObservation + Send + Sync>,
    pub(crate) platform: Arc<dyn Fn() -> Result<FederationPlatformProbe, ApiError> + Send + Sync>,
    pub(crate) engram: Arc<
        dyn Fn(&FederationEngramProbeCommand) -> FederationEngramOnboardingOutcome + Send + Sync,
    >,
}

impl FederationOnboardingIo {
    pub(crate) fn local(directory: PathBuf) -> Self {
        Self::local_with_image(directory, capture_federation_process_image())
    }

    pub(crate) fn local_with_image(directory: PathBuf, image: Arc<FederationProcessImage>) -> Self {
        let probe_directory = directory.clone();
        let profile_image = image.clone();
        Self {
            profile: Arc::new(move || {
                federation_local_execution_profile(&directory, &profile_image)
            }),
            image: Arc::new(move || image.observe()),
            platform: Arc::new(move || federation_local_platform_probe(&probe_directory)),
            engram: Arc::new(run_federation_engram_probe),
        }
    }
}

pub(crate) fn federation_probe_command(
    program: &str,
    args: &[&str],
    directory: &FsPath,
) -> Result<String, ApiError> {
    federation_probe_command_with(program, args, directory, |program, args, directory| {
        #[cfg(windows)]
        let mut command = windows_native::LaunchSpec::new(program);
        #[cfg(not(windows))]
        let mut command = Command::new(program);
        command.args(args).current_dir(directory);
        run_bounded_read_command(
            &mut command,
            std::time::Instant::now() + FEDERATION_PROBE_TIMEOUT,
            4096,
            true,
        )
    })
}

pub(crate) fn federation_probe_command_with(
    program: &str,
    args: &[&str],
    directory: &FsPath,
    runner: impl FnOnce(&str, &[&str], &FsPath) -> Result<std::process::Output>,
) -> Result<String, ApiError> {
    let output = runner(program, args, directory).map_err(|error| {
        let message =
            format!("isolated platform probe could not spawn and reap its child: {error:#}");
        eprintln!("federation onboarding> {message}");
        ApiError::from_status(StatusCode::SERVICE_UNAVAILABLE, message)
    })?;
    if !output.status.success() {
        return Err(ApiError::from_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "isolated platform probe child failed",
        ));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| ApiError::bad_gateway("invalid platform probe output"))?;
    Ok(text.trim().to_owned())
}

fn federation_local_execution_profile(
    directory: &FsPath,
    image: &FederationProcessImage,
) -> Result<FederationExecutionProfile, ApiError> {
    federation_execution_profile_with_probe(directory, image, federation_probe_command)
}

pub(crate) fn federation_execution_profile_with_probe(
    directory: &FsPath,
    image: &FederationProcessImage,
    probe: impl Fn(&str, &[&str], &FsPath) -> Result<String, ApiError>,
) -> Result<FederationExecutionProfile, ApiError> {
    let binary_sha256 = match image.observe() {
        FederationImageObservation::Known(identity) => identity.sha256,
        FederationImageObservation::Unknown => String::new(),
    };
    // A compiler is useful evidence, not a prerequisite for an installed host.
    let toolchain_identity =
        federation_toolchain_observation(probe("rustc", &["--version"], directory));
    Ok(FederationExecutionProfile {
        protocol_version: u32::from(FEDERATION_PROTOCOL_VERSION),
        schema_version: FEDERATION_PROFILE_SCHEMA_VERSION.to_owned(),
        binary_sha256,
        toolchain_identity,
    })
}

pub(crate) fn federation_local_platform_probe(
    directory: &FsPath,
) -> Result<FederationPlatformProbe, ApiError> {
    federation_platform_probe_with(directory, federation_probe_command)
}

fn federation_toolchain_observation(observed: Result<String, ApiError>) -> String {
    observed
        .ok()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "unavailable".to_owned())
}

pub(crate) fn federation_platform_probe_with(
    directory: &FsPath,
    probe: impl Fn(&str, &[&str], &FsPath) -> Result<String, ApiError>,
) -> Result<FederationPlatformProbe, ApiError> {
    let directory = fs::canonicalize(directory).map_err(|_| {
        ApiError::from_status(
            StatusCode::SERVICE_UNAVAILABLE,
            "isolated probe directory is unavailable",
        )
    })?;
    let executable = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|_| ApiError::internal("isolated probe binary path is unavailable"))?;
    #[cfg(windows)]
    let (program, args, dialect) = (
        "cmd.exe",
        vec!["/d", "/s", "/c", "echo TERMAL_PROBE_WAKE"],
        "cmd",
    );
    #[cfg(not(windows))]
    let (program, args, dialect) = ("/bin/sh", vec!["-c", "printf TERMAL_PROBE_WAKE"], "posix");
    let output = probe(program, &args, &directory)?;
    let toolchain_identity =
        federation_toolchain_observation(probe("rustc", &["--version"], &directory));
    Ok(FederationPlatformProbe {
        platform: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        shell_dialect: dialect.to_owned(),
        paths_resolved: executable.is_file() && directory.is_dir(),
        child_spawned_and_reaped: output == "TERMAL_PROBE_WAKE",
        toolchain_identity,
    })
}
