// Host-private signing custody for a live detached FULL. Registration and
// native command observation authorize this operation independently of credit.
use super::disk::{
    TestRunDirAdmission, TestRunJson, test_run_check_dir_admission, test_run_locator_identity,
    test_run_read_json,
};
use super::registration::{TestRunRegistration, test_run_registration_identity};
use super::selected_launch::canonical_launcher_cwd;
use super::{TestRunPreset, is_canonical_test_run_id};
use crate::api::run_blocking_api;
use crate::codex::CodexCancellationCall;
use crate::engram::check::{engram_private_stop_command_words, engram_program_name};
use crate::engram::host_adapter::sha256_hex;
use crate::engram::turn_checks::EngramHost;
use crate::host_reads::bounded_file_read::file_metadata_is_link;
use crate::session::RuntimeToken;
use crate::state::{AppState, StateInner};
use crate::wire::ApiError;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PrivateCancellationRequest {
    Retain {
        key: String,
        #[serde(rename = "workerPid")]
        worker_pid: u32,
    },
    Stop,
}

pub(crate) struct CancellationCustody {
    registration: TestRunRegistration,
    launch: CodexCancellationCall,
    worker_pid: u32,
    key: Zeroizing<String>,
}

impl fmt::Debug for CancellationCustody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellationCustody")
            .field("run_id", &self.registration.run_id)
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub(crate) fn observe_private_cancellation_terminal(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        thread: &str,
        turn: &str,
        item: &Value,
    ) {
        let inner = self.inner.lock().expect("state mutex poisoned");
        for custody in inner.test_runs.cancellation_custody.values() {
            if attempt_matches_owner(&inner, &custody.registration, session) {
                custody.launch.observe_terminal(runtime, thread, turn, item);
            }
        }
    }
}

pub(super) fn retire_cancellation_custody(inner: &mut StateInner) {
    let mut custody = std::mem::take(&mut inner.test_runs.cancellation_custody);
    custody.retain(|run_id, entry| {
        let owner = &entry.registration.owning_session_id;
        registered_attempt(inner, run_id, owner)
            .is_ok_and(|current| current.matches_registration_snapshot(&entry.registration))
            && !inner.test_runs.find(run_id).is_some_and(|run| {
                run.disk.is_terminal()
                    && run.disk.request_identity.as_ref()
                        == Some(&entry.registration.request_identity)
                    && run.disk.locator_identity == entry.registration.locator_identity
            })
    });
    inner.test_runs.cancellation_custody = custody;
}

#[derive(Serialize)]
struct Stall<'a> {
    stage: &'a str,
    episode: u64,
    pid: u64,
}

fn unavailable() -> ApiError {
    ApiError::conflict("private cancellation has no matching live owner, attempt, or custody")
}

fn attempt_matches_owner(inner: &StateInner, row: &TestRunRegistration, session: &str) -> bool {
    let Some(origin) = row.native_origin.as_ref() else {
        return false;
    };
    row.initiating_session_id == session
        && row.owning_session_id == session
        && origin.native_session_id == session
        && inner.federation.local.as_ref() == Some(&origin.host)
        && row.project_id.as_deref() == Some(origin.project_id.as_str())
        && inner.find_session_index(session).is_some_and(|index| {
            let record = &inner.sessions[index];
            record.federation_native_creation_id == origin.native_creation_id
                && record.session.project_id == row.project_id
        })
}

fn registered_attempt<'a>(
    inner: &'a StateInner,
    run_id: &str,
    session: &str,
) -> Result<&'a TestRunRegistration, ApiError> {
    inner
        .test_run_registrations
        .get(run_id)
        .filter(|row| {
            inner.test_runs.registered.contains(run_id)
                && row.preset == TestRunPreset::Full
                && row.detached == Some(true)
                && row.locator_identity.is_some()
                && attempt_matches_owner(inner, row, session)
        })
        .ok_or_else(unavailable)
}

fn read_record(path: &Path) -> Result<Value, ApiError> {
    match test_run_read_json(path) {
        TestRunJson::Parsed(value, _, _) => Ok(value),
        _ => Err(unavailable()),
    }
}

fn validated_directory(row: &TestRunRegistration) -> Result<PathBuf, ApiError> {
    let path = Path::new(&row.run_directory);
    if !matches!(
        test_run_check_dir_admission(path),
        TestRunDirAdmission::Admitted
    ) || fs::symlink_metadata(path).is_ok_and(|metadata| file_metadata_is_link(&metadata))
        || test_run_locator_identity(path) != row.locator_identity
    {
        return Err(unavailable());
    }
    let directory = fs::canonicalize(path).map_err(|_| unavailable())?;
    let request = read_record(&directory.join("request.json"))?;
    if test_run_registration_identity(&request)? != row.request_identity {
        return Err(unavailable());
    }
    Ok(directory)
}

fn owns_launcher_script(script: &str, cwd: &Path, row: &TestRunRegistration) -> bool {
    fs::canonicalize(cwd.join(script))
        .ok()
        .zip(fs::canonicalize(Path::new(&row.worktree).join("scripts/test-launcher.mjs")).ok())
        .is_some_and(|(executed, registered)| executed == registered)
}

fn launch_matches(proof: &CodexCancellationCall, row: &TestRunRegistration) -> bool {
    let Some(command) = EngramHost::recognized_check(&proof.command) else {
        return false;
    };
    proof.is_detached_full_start()
        && row.permits_execution(&proof.execution_id)
        && canonical_launcher_cwd(&proof.cwd, &command).is_some_and(|cwd| {
            command
                .argv
                .get(1)
                .is_some_and(|script| owns_launcher_script(script, &cwd, row))
        })
}

fn stop_matches(
    proof: &CodexCancellationCall,
    row: &TestRunRegistration,
    directory: &Path,
) -> bool {
    let Some(words) = engram_private_stop_command_words(&proof.command) else {
        return false;
    };
    let [program, script, cancel, stalled, requested] = words.as_slice() else {
        return false;
    };
    engram_program_name(program) == "node"
        && cancel == "cancel"
        && stalled == "--stalled"
        && owns_launcher_script(script, Path::new(&proof.cwd), row)
        && fs::canonicalize(Path::new(&proof.cwd).join(requested))
            .ok()
            .as_deref()
            == Some(directory)
}

fn running_result(directory: &Path, run_id: &str) -> Result<Value, ApiError> {
    let result = read_record(&directory.join("results.json"))?;
    if result["runId"].as_str() != Some(run_id)
        || result["state"].as_str() != Some("running")
        || !result["ended"].is_null()
    {
        return Err(ApiError::conflict("this run is no longer active"));
    }
    Ok(result)
}

fn stalled_command(result: &Value) -> Result<Stall<'_>, ApiError> {
    let mut stalled = ["preflight", "toolchainProbes", "stages"]
        .into_iter()
        .filter_map(|key| result[key].as_array())
        .flatten()
        .filter(|entry| entry["state"] == "running" && entry["stall"]["state"] == "stalled");
    let current = stalled
        .next()
        .filter(|_| stalled.next().is_none())
        .ok_or_else(|| ApiError::conflict("no unique current stalled command"))?;
    let observation = &current["stall"];
    Ok(Stall {
        stage: current["name"]
            .as_str()
            .filter(|name| super::disk::test_run_valid_stage_name(name))
            .ok_or_else(unavailable)?,
        episode: observation["episode"]
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(unavailable)?,
        pid: observation["pid"]
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(unavailable)?,
    })
}

fn signed_request(key: &str, run_id: &str, stall: &Stall<'_>) -> Vec<u8> {
    #[derive(Serialize)]
    struct SignedRequest<'a> {
        stall: &'a Stall<'a>,
        mac: String,
    }

    let bytes = serde_json::to_vec(&(run_id, stall)).expect("bounded cancellation request");
    let mut signer = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts this key");
    signer.update(&bytes);
    let mac = format!("{:x}", signer.finalize().into_bytes());
    serde_json::to_vec(&SignedRequest { stall, mac }).expect("bounded cancellation record")
}

fn publish_request(directory: &Path, payload: &[u8]) -> Result<(), ApiError> {
    let temporary = directory.join(format!("cancel-request.json.{}.tmp", Uuid::new_v4()));
    let destination = directory.join("cancel-request.json");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|_| ApiError::conflict("cancellation request could not be staged"))?;
    let written = file.write_all(payload);
    drop(file);
    let published = written.and_then(|()| fs::hard_link(&temporary, destination));
    let _ = fs::remove_file(temporary);
    published.map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            ApiError::conflict("this run already has a pending cancellation request")
        } else {
            ApiError::conflict("cancellation request could not be published")
        }
    })
}

fn validate_current(
    inner: &StateInner,
    proof: &CodexCancellationCall,
    expected: &TestRunRegistration,
    session: &str,
) -> Result<(), ApiError> {
    let current = registered_attempt(inner, &expected.run_id, session)?;
    if !current.matches_registration_snapshot(expected) || !proof.is_live(inner, session) {
        return Err(unavailable());
    }
    Ok(())
}

fn validate_worker(results: &Value, pid: u32, key: &str) -> Result<(), ApiError> {
    if pid == 0
        || results["pid"].as_u64() != Some(u64::from(pid))
        || results["cancellationKeyDigest"].as_str() != Some(sha256_hex(key.as_bytes()).as_str())
    {
        return Err(ApiError::conflict(
            "the running worker does not match private cancellation custody",
        ));
    }
    Ok(())
}

fn validate_locator(locator: &Path, directory: &Path) -> Result<(), ApiError> {
    if fs::canonicalize(locator).ok().as_deref() != Some(directory) {
        return Err(ApiError::conflict(
            "original launcher RUN locator does not match this attempt",
        ));
    }
    Ok(())
}

fn current_custody<'a>(
    inner: &'a StateInner,
    proof: &CodexCancellationCall,
    expected: &TestRunRegistration,
    session: &str,
) -> Result<&'a CancellationCustody, ApiError> {
    validate_current(inner, proof, expected, session)?;
    inner
        .test_runs
        .cancellation_custody
        .get(&expected.run_id)
        .filter(|saved| {
            saved.registration.matches_registration_snapshot(expected)
                && saved.launch.shares_runtime(proof)
        })
        .ok_or_else(unavailable)
}

pub(crate) async fn private_test_run_cancellation(
    AxumPath((session, run_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<axum::Json<PrivateCancellationRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    if !cfg!(windows) || !is_canonical_test_run_id(&run_id) {
        return Err(unavailable());
    }
    let axum::Json(request) =
        body.map_err(|_| ApiError::bad_request("invalid private cancellation request"))?;
    let header = |name| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|part| !part.is_empty() && part.len() <= 256)
            .map(str::to_owned)
            .ok_or_else(unavailable)
    };
    let thread = header("x-termal-codex-thread")?;
    let call = header("x-termal-codex-call")?;
    let expected = registered_attempt(
        &state.inner.lock().expect("state mutex poisoned"),
        &run_id,
        &session,
    )?
    .clone();
    let proof = state
        .codex_cancellation_call(session.clone(), thread, call)
        .await?;
    run_blocking_api(move || {
        let directory = validated_directory(&expected)?;
        match request {
            PrivateCancellationRequest::Retain { key, worker_pid } => {
                let key = Zeroizing::new(key);
                if key.len() != 64
                    || !key
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    || !launch_matches(&proof, &expected)
                {
                    return Err(unavailable());
                }
                let results = running_result(&directory, &run_id)?;
                validate_worker(&results, worker_pid, &key)?;
                let locator = proof.launcher_locator()?;
                if let Some(locator) = &locator {
                    validate_locator(locator, &directory)?;
                }
                let mut inner = state.inner.lock().expect("state mutex poisoned");
                validate_current(&inner, &proof, &expected, &session)?;
                let available = locator.is_some() && proof.launcher_locator()? == locator;
                let entries = &mut inner.test_runs.cancellation_custody;
                if let Some(prior) = entries.get(&run_id) {
                    if prior.launch.execution_id != proof.execution_id
                        || prior.worker_pid != worker_pid
                        || *prior.key != *key
                    {
                        return Err(unavailable());
                    }
                } else {
                    entries.insert(
                        run_id,
                        CancellationCustody {
                            registration: expected,
                            launch: proof,
                            worker_pid,
                            key,
                        },
                    );
                }
                Ok(if available {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::ACCEPTED
                })
            }
            PrivateCancellationRequest::Stop => {
                if !stop_matches(&proof, &expected, &directory) {
                    return Err(unavailable());
                }
                let results = running_result(&directory, &run_id)?;
                let stall = stalled_command(&results)?;
                let locator = {
                    let inner = state.inner.lock().expect("state mutex poisoned");
                    current_custody(&inner, &proof, &expected, &session)?
                        .launch
                        .launcher_locator()?
                        .ok_or_else(|| {
                            ApiError::conflict(
                                "host has no original launcher RUN observation for this attempt",
                            )
                        })?
                };
                validate_locator(&locator, &directory)?;
                let inner = state.inner.lock().expect("state mutex poisoned");
                let custody = current_custody(&inner, &proof, &expected, &session)?;
                if custody.launch.launcher_locator()?.as_ref() != Some(&locator) {
                    return Err(ApiError::conflict(
                        "original launcher RUN locator does not match this attempt",
                    ));
                }
                validate_worker(&results, custody.worker_pid, &custody.key)?;
                publish_request(&directory, &signed_request(&custody.key, &run_id, &stall))?;
                Ok(StatusCode::NO_CONTENT)
            }
        }
    })
    .await
}
