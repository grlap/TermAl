// Owns the profile-gated external Engram verification command adapter.
// Does not implement Engram checks or interpret task-sync authority. New O1
// boundary; commands are configured only by the local operator, never over L1.

use crate::federation::onboarding::probe::FEDERATION_PROBE_TIMEOUT;
use crate::federation::onboarding::record::{
    FederationEngramOnboardingOutcome, FederationEngramProbeStatus, FederationEngramProbeSummary,
};
#[cfg(not(windows))]
use crate::host::command::Command;
use crate::host_reads::bounded_read::run_bounded_read_command;
#[cfg(windows)]
use crate::windows_native;
use crate::wire::ApiError;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationEngramProbeCommand {
    pub(crate) binary: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) project_root: PathBuf,
    #[serde(default)]
    pub(crate) json_summary: bool,
}

impl FederationEngramProbeCommand {
    pub(crate) fn validate(&self) -> Result<(), ApiError> {
        if !self.binary.is_absolute()
            || !self.project_root.is_absolute()
            || self.args.len() > 32
            || self
                .args
                .iter()
                .any(|arg| arg.len() > 4096 || arg.contains('\0'))
        {
            return Err(ApiError::bad_request(
                "invalid local Engram verification command",
            ));
        }
        Ok(())
    }
}

pub(crate) fn run_federation_engram_probe(
    config: &FederationEngramProbeCommand,
) -> FederationEngramOnboardingOutcome {
    run_federation_engram_probe_with(config, |config| {
        #[cfg(windows)]
        let mut command = windows_native::LaunchSpec::new(&config.binary);
        #[cfg(not(windows))]
        let mut command = Command::new(&config.binary);
        command.args(&config.args).current_dir(&config.project_root);
        run_bounded_read_command(
            &mut command,
            std::time::Instant::now() + FEDERATION_PROBE_TIMEOUT,
            4096,
            true,
        )
    })
}

pub(crate) fn run_federation_engram_probe_with(
    config: &FederationEngramProbeCommand,
    runner: impl FnOnce(&FederationEngramProbeCommand) -> Result<std::process::Output>,
) -> FederationEngramOnboardingOutcome {
    if config.validate().is_err() {
        return FederationEngramOnboardingOutcome::unavailable();
    }
    let result = runner(config);
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            let mut outcome = FederationEngramOnboardingOutcome::unavailable();
            outcome.reason = format!("Engram external verification unavailable: {error:#}");
            eprintln!("federation onboarding> {}", outcome.reason);
            return outcome;
        }
    };
    let summary = if config.json_summary {
        match serde_json::from_slice::<FederationEngramProbeSummary>(&output.stdout) {
            Ok(summary)
                if summary.checks.len() <= 32
                    && summary.checks.iter().all(|check| {
                        check.len() <= 160 && !check.chars().any(char::is_control)
                    }) =>
            {
                Some(summary)
            }
            _ => {
                return FederationEngramOnboardingOutcome {
                    status: FederationEngramProbeStatus::Fail,
                    exit_code: output.status.code(),
                    summary: None,
                    reason: "Engram verification summary invalid".to_owned(),
                };
            }
        }
    } else {
        None
    };
    let passed = output.status.success() && summary.as_ref().is_none_or(|summary| summary.passed);
    FederationEngramOnboardingOutcome {
        status: if passed {
            FederationEngramProbeStatus::Pass
        } else {
            FederationEngramProbeStatus::Fail
        },
        exit_code: output.status.code(),
        summary,
        reason: if passed {
            "Engram external verification passed"
        } else {
            "Engram external verification failed"
        }
        .to_owned(),
    }
}
