// The record's two files beside the run: the frozen body and the progress
// state file, their names, the synced write, and reading the frozen body
// back exactly and against the record the host builds again. New file,
// split from engram_verification_record.rs.

use crate::engram_verification_record::body::EngramVerificationRecordBody;
use crate::engram_verification_record::build::{
    engram_verification_record_build_body, engram_verification_record_parse,
};
use crate::engram_verification_record::progress::{
    EngramVerificationRecordFrozen, EngramVerificationRecordProgress,
};
use crate::test_run_registration::TestRunRegistration;
use crate::test_runs_disk::{TestRunJson, test_run_read_json};
use anyhow::Result;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::{fs, io};

/// The frozen body's file in the run directory: written once, never rebuilt.
pub(crate) const ENGRAM_VERIFICATION_RECORD_BODY_FILE: &str = "engram-verification-record.json";

/// The record's progress beside the body: pending (and why), settled, or
/// rejected. Informational: a received, settled or rejected record is decided
/// by the host's own `TestRunVerificationAck` on the registration, never by
/// this file, which an agent can write.
pub(crate) const ENGRAM_VERIFICATION_RECORD_STATE_FILE: &str =
    "engram-verification-record-state.json";

/// Writes `bytes` at `path` through a synced temporary file and a rename.
pub(crate) fn engram_verification_record_write(path: &FsPath, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("json.tmp");
    let mut file = fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

pub(crate) fn engram_verification_record_progress(
    run_dir: &FsPath,
) -> Option<EngramVerificationRecordProgress> {
    let text = fs::read_to_string(run_dir.join(ENGRAM_VERIFICATION_RECORD_STATE_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Records `progress` beside the run when it differs from what is there, so
/// an unchanged pending reason is neither rewritten nor logged again.
/// Writes `progress` to the state file beside the run, a copy the launcher
/// summary reads; whether the file holds it now. A failure is logged.
pub(crate) fn engram_verification_record_set_progress(
    run_dir: &FsPath,
    run_id: &str,
    progress: EngramVerificationRecordProgress,
) -> bool {
    match engram_verification_record_put_progress(run_dir, &progress) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("engram> run={run_id} verification record state not written: {error}");
            false
        }
    }
}

/// `engram_verification_record_set_progress` without its log line.
pub(super) fn engram_verification_record_put_progress(
    run_dir: &FsPath,
    progress: &EngramVerificationRecordProgress,
) -> io::Result<()> {
    if engram_verification_record_progress(run_dir).as_ref() == Some(progress) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(progress).map_err(io::Error::other)?;
    engram_verification_record_write(&run_dir.join(ENGRAM_VERIFICATION_RECORD_STATE_FILE), &bytes)
}

/// The frozen body beside `run_dir`, read back exactly; `None` when it is
/// missing or does not read back to its own bytes.
pub(crate) fn engram_verification_record_frozen(
    run_dir: &FsPath,
    run_id: &str,
) -> Option<EngramVerificationRecordFrozen> {
    let text = fs::read_to_string(run_dir.join(ENGRAM_VERIFICATION_RECORD_BODY_FILE)).ok()?;
    engram_verification_record_frozen_text(run_dir, run_id, &text)
}

pub(super) fn engram_verification_record_frozen_text(
    run_dir: &FsPath,
    run_id: &str,
    text: &str,
) -> Option<EngramVerificationRecordFrozen> {
    let (record, body) = engram_verification_record_parse(text)?;
    Some(EngramVerificationRecordFrozen {
        run_dir: run_dir.to_path_buf(),
        run_id: run_id.to_owned(),
        record,
        body,
    })
}

/// The frozen body's text beside the run: `Ok(None)` when there is none,
/// `Ok(Some(None))` when its bytes were read but are not UTF-8 (a body that
/// does not parse), `Err(())` when it cannot be read just now (a read to try
/// again later, never a refusal of the body).
pub(super) fn engram_verification_record_body_text(
    run_dir: &FsPath,
) -> Result<Option<Option<String>>, ()> {
    match fs::read(run_dir.join(ENGRAM_VERIFICATION_RECORD_BODY_FILE)) {
        Ok(bytes) => Ok(Some(String::from_utf8(bytes).ok())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// Whether `body` is exactly the record the host builds again from its own
/// `registration` and the run's request and results beside it: the check a
/// frozen body read back from the run directory must pass before anything is
/// sent, settled or admitted from it.
pub(crate) fn engram_verification_record_is_host_body(
    registration: &TestRunRegistration,
    body: &EngramVerificationRecordBody,
) -> bool {
    let run_dir = PathBuf::from(&registration.run_directory);
    let (TestRunJson::Parsed(request, _, _), TestRunJson::Parsed(results, _, _)) = (
        test_run_read_json(&run_dir.join("request.json")),
        test_run_read_json(&run_dir.join("results.json")),
    ) else {
        return false;
    };
    engram_verification_record_build_body(registration, &request, &results, Some(&body.input))
        .is_ok_and(|rebuilt| rebuilt == *body)
}
