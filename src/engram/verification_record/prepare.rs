// Looking at one registered run before any call to Engram: whether it is
// bound and emits, its request and terminal results as one read, freezing
// or reading back the body, retiring a legacy record, and authenticating a
// rejected body against the run's results. New file, split from
// engram_verification_record.rs.

use crate::engram::source::{engram_source_id_change_detail, engram_source_id_differences};
use crate::engram::verification_record::body::{
    EngramVerificationRecordBody, EngramVerificationRecordInput,
};
use crate::engram::verification_record::build::{
    EngramVerificationRecordBuildError, engram_verification_record_build_body,
    engram_verification_record_parse, engram_verification_record_results_are_terminal,
    engram_verification_record_text, engram_verification_record_try_build_body,
};
use crate::engram::verification_record::classify::engram_verification_record_registration_unclassified_stages;
use crate::engram::verification_record::files::{
    ENGRAM_VERIFICATION_RECORD_BODY_FILE, engram_verification_record_body_text,
    engram_verification_record_frozen_text, engram_verification_record_set_progress,
    engram_verification_record_write,
};
use crate::engram::verification_record::progress::{
    EngramVerificationRecordFrozen, EngramVerificationRecordPending,
    EngramVerificationRecordPrepared, EngramVerificationRecordProgress,
    EngramVerificationRecordStep, TestRunVerificationAck,
    engram_verification_record_digest_answers,
};
use crate::engram::verification_record::receipt::{
    engram_verification_record_producer_refusal, engram_verification_record_receipt_check,
};
use crate::engram::verification_record::settle::engram_verification_record_row_matches;
use crate::engram::verification_record::tick::count_verification_disk_probe;
use crate::state::AppState;
use crate::test_run::TestRunState;
use crate::test_run::{TEST_RUN_JSON_MAX_BYTES, TestRunJson, test_run_read_json};
use crate::test_run::{
    TestRunCommittedInput, TestRunRegistration, test_run_compact_is_installed,
    test_run_registration_identity, test_run_request_is_committed_input,
    test_run_terminal_digest_matches,
};
use serde_json::Value;
use std::path::{Path as FsPath, PathBuf};
use std::{fs, io};

/// Whether a registration is bound the way a committed-input registration is
/// (src/test_run/named_root.rs): a claim, its named root and its store.
pub(crate) fn engram_verification_record_registration_bound(
    registration: &TestRunRegistration,
) -> bool {
    registration.work_binding.is_some()
        && registration.named_root.is_some()
        && registration.authority_store.is_some()
}

/// What a bound run's own request and terminal results, which its record is
/// built from, come to on one read. Reads only; writes nothing.
pub(crate) enum EngramVerificationRecordInputs {
    /// Both read: the request and the terminal results.
    Read(Value, Value),
    /// The results are not terminal yet: read again later.
    Waiting,
    /// The request or results could not be read just now (a failed read, or
    /// launcher results that do not parse): read again later. Unlike
    /// `Waiting`, this read decided nothing about the run.
    Unreadable,
    /// No results file beside a readable request: a run still going, which
    /// the producer looks at again later. Of a run already known to have
    /// finished, the results are gone.
    ResultsMissing,
    /// Files that were read, or are gone, from which no record is built: an
    /// unbound run, a missing or malformed request, a request that is not
    /// committed input or not the registered one, or results that hold no
    /// committed-input record.
    NotEligible,
    /// A declared native run's results over the run JSON bound.
    NativeResultsTooLarge,
    /// A launcher run's results over the run JSON bound, which are not read:
    /// the producer looks again later. Of a run already known to have
    /// finished, its results were rewritten past what a record is built
    /// from.
    ResultsTooLarge,
    /// A declared native run whose host-written terminal is recorded, but
    /// whose results now read as something else: the producer looks again
    /// later. Of a run already known to have finished, they were rewritten
    /// after the host wrote them, which no later read undoes; a look begun
    /// earlier may have read them while the host was still publishing them.
    NativeResultsChanged,
}

impl EngramVerificationRecordInputs {
    /// Whether these inputs, read for a run already known to have finished,
    /// can no longer make a record: its files were removed or rewritten.
    /// What the producer's look keeps for a run wait
    /// (`EngramVerificationRecordLook::NoRecord`).
    pub(crate) fn make_no_record_of_a_finished_run(&self) -> bool {
        matches!(
            self,
            Self::NotEligible
                | Self::ResultsMissing
                | Self::ResultsTooLarge
                | Self::NativeResultsChanged
        )
    }
}

pub(crate) fn engram_verification_record_inputs(
    registration: &TestRunRegistration,
) -> EngramVerificationRecordInputs {
    use EngramVerificationRecordInputs as Inputs;
    if !engram_verification_record_registration_bound(registration) {
        return Inputs::NotEligible;
    }
    let run_dir = PathBuf::from(&registration.run_directory);
    let request = match test_run_read_json(&run_dir.join("request.json")) {
        TestRunJson::Parsed(request, _, _) => request,
        // A read that failed just now (a version race or a filesystem
        // error) is read again on a later tick; it is never a refusal.
        TestRunJson::Failed(_) => return Inputs::Unreadable,
        _ => return Inputs::NotEligible,
    };
    if !test_run_request_is_committed_input(&request) && registration.declared_native.is_none() {
        return Inputs::NotEligible;
    }
    if test_run_registration_identity(&request).ok().as_ref()
        != Some(&registration.request_identity)
    {
        return Inputs::NotEligible;
    }
    let results = match test_run_read_json(&run_dir.join("results.json")) {
        TestRunJson::Parsed(results, _, _)
            if engram_verification_record_results_are_terminal(registration, &results) =>
        {
            results
        }
        TestRunJson::TooLarge if registration.declared_native.is_some() => {
            return Inputs::NativeResultsTooLarge;
        }
        // Read whole, whether it parses or not, but not the terminal the host
        // wrote and recorded: rewritten since.
        TestRunJson::Parsed(..) | TestRunJson::Malformed(..)
            if registration.declared_native.is_some()
                && registration.declared_terminal.is_some() =>
        {
            return Inputs::NativeResultsChanged;
        }
        TestRunJson::TooLarge => return Inputs::ResultsTooLarge,
        TestRunJson::Missing => return Inputs::ResultsMissing,
        TestRunJson::Failed(_) | TestRunJson::Malformed(..) => return Inputs::Unreadable,
        _ => return Inputs::Waiting,
    };
    // A run whose results hold no committed-input record never emits; only
    // a record that cannot be built from a present one is held pending.
    if registration.declared_native.is_none() && TestRunCommittedInput::read(&results).is_none() {
        return Inputs::NotEligible;
    }
    Inputs::Read(request, results)
}

impl AppState {
    /// Authenticate the same results used to rebuild the body. Older
    /// rejections lack a body digest and need the original launch
    /// observation's terminal digest as independent host evidence.
    pub(crate) fn engram_rejected_verification_body_matches(
        &self,
        registration: &TestRunRegistration,
        body: &EngramVerificationRecordBody,
    ) -> bool {
        let Some(TestRunVerificationAck::Rejected {
            producer_body_digest,
            ..
        }) = &registration.verification_record
        else {
            return false;
        };
        let run_dir = FsPath::new(&registration.run_directory);
        let (TestRunJson::Parsed(request, _, _), TestRunJson::Parsed(results, digest, _)) = (
            test_run_read_json(&run_dir.join("request.json")),
            test_run_read_json(&run_dir.join("results.json")),
        ) else {
            return false;
        };
        if test_run_registration_identity(&request).ok().as_ref()
            != Some(&registration.request_identity)
            || !engram_verification_record_build_body(
                registration,
                &request,
                &results,
                Some(&body.input),
            )
            .is_ok_and(|rebuilt| rebuilt == *body)
        {
            return false;
        }
        if let Some(expected) = producer_body_digest {
            return engram_verification_record_digest_answers(expected, body);
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let live = inner
            .test_run_observations
            .index()
            .artifact_run(&registration.run_id)
            .filter_map(|key| inner.test_run_observations.get(key));
        let compacted = inner
            .test_run_compacted
            .get(&registration.run_id)
            .filter(|row| row.compacted && test_run_compact_is_installed(&*inner, row))
            .into_iter()
            .flat_map(|row| &row.observations);
        let mut terminals = live
            .chain(compacted)
            .filter(|row| engram_verification_record_row_matches(row, registration))
            .filter_map(|row| {
                let digest = row.artifact.as_ref()?.terminal_digest.as_deref()?;
                Some((row.summary.state, digest))
            });
        let matches = |(state, retained): (TestRunState, &str)| {
            state == TestRunState::Passed
                && test_run_terminal_digest_matches(Some(&digest), retained)
        };
        terminals.next().is_some_and(matches) && terminals.all(matches)
    }
}

/// Looks at one registered run off the state lock: whether it emits, and
/// when it does, its frozen record, built and persisted on the first look.
/// The run directory is the launcher's and so an agent's to write: on every
/// later look the frozen body is read back and must equal, exactly, the
/// record the host builds again from its own registration and the run's
/// request and results; any other body (one written before the host froze
/// it, changed since, or over changed run files) is `BodyMismatch`, never
/// sent nor settled from. A held receipt is settled from only once it
/// answers that validated body (`engram_verification_record_receipt_check`).
/// The record's own progress is read first, from what the host observed and
/// kept on `registration` (`TestRunVerificationAck`), never from the state
/// file beside the run: a finished run's producer body is never rebuilt, and a
/// file that claims a receipt, a settlement or a rejection the host never
/// observed neither holds nor stops the send.
pub(crate) fn engram_verification_record_prepare(
    registration: &TestRunRegistration,
) -> EngramVerificationRecordPrepared {
    engram_verification_record_prepare_noting(registration, &std::cell::Cell::new(false))
}

/// `engram_verification_record_prepare`, setting `no_record` to whether the
/// run's own request and results, as the last read this decision made of them
/// found them, make no record
/// (`EngramVerificationRecordInputs::make_no_record_of_a_finished_run`); left
/// as it is when the decision read neither.
pub(super) fn engram_verification_record_prepare_noting(
    registration: &TestRunRegistration,
    no_record: &std::cell::Cell<bool>,
) -> EngramVerificationRecordPrepared {
    use EngramVerificationRecordBuildError::Invalid;
    use EngramVerificationRecordPrepared as Prepared;
    if !engram_verification_record_registration_bound(registration) {
        return Prepared::NotEligible;
    }
    let run_dir = PathBuf::from(&registration.run_directory);
    let pending = |reason: EngramVerificationRecordPending| {
        engram_verification_record_set_progress(
            &run_dir,
            &registration.run_id,
            EngramVerificationRecordProgress::Pending {
                reason: reason.clone(),
            },
        );
        Prepared::Pending(reason)
    };
    let held = match &registration.verification_record {
        Some(
            TestRunVerificationAck::Settled { .. }
            | TestRunVerificationAck::Unassociated { .. }
            | TestRunVerificationAck::Rejected { .. }
            | TestRunVerificationAck::LocalUnclassified { .. },
        ) => {
            return Prepared::Finished;
        }
        Some(TestRunVerificationAck::Received {
            receipt,
            body_digest,
        }) => Some((receipt.clone(), body_digest.clone())),
        Some(TestRunVerificationAck::BindingRetry { .. }) | None => None,
    };
    count_verification_disk_probe();
    // The run's own request and terminal results, as the record is built
    // from; `Err` is what the look comes to without them.
    let inputs = || -> std::result::Result<(Value, Value), Prepared> {
        let read = engram_verification_record_inputs(registration);
        no_record.set(read.make_no_record_of_a_finished_run());
        match read {
            EngramVerificationRecordInputs::Read(request, results) => Ok((request, results)),
            EngramVerificationRecordInputs::Waiting
            | EngramVerificationRecordInputs::Unreadable
            | EngramVerificationRecordInputs::ResultsMissing
            | EngramVerificationRecordInputs::ResultsTooLarge
            | EngramVerificationRecordInputs::NativeResultsChanged => Err(Prepared::Waiting),
            EngramVerificationRecordInputs::NotEligible => Err(Prepared::NotEligible),
            EngramVerificationRecordInputs::NativeResultsTooLarge => {
                Err(pending(EngramVerificationRecordPending::BodyNotBuilt {
                    detail: format!(
                        "native_results_too_large: exceeds the existing {TEST_RUN_JSON_MAX_BYTES} byte run JSON bound"
                    ),
                }))
            }
        }
    };
    // Answered: settled from the receipt, never built or sent again, once
    // the frozen body is the host's own record and the receipt answers it.
    // When the entire run directory is gone, the held receipt becomes final
    // `Unassociated` so the host keeps the receipt and stops retrying. A body
    // that no longer reads back while the directory still exists, or is not
    // the host's, keeps the receipt as it is; a receipt that does not answer
    // it is not settled from, and the same body goes again under the same key.
    // A body that is the host's record of rewritten run files, but not the
    // body the receipt answered, is never settled from that receipt.
    if let Some((receipt, body_digest)) = held {
        // A body that cannot be read just now is read again later; one that
        // is gone or does not parse is unreadable.
        let Ok(text) = engram_verification_record_body_text(&run_dir) else {
            return Prepared::Waiting;
        };
        if text.is_none()
            && fs::symlink_metadata(&run_dir)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return Prepared::MissingRunDirectory {
                receipt,
                body_digest,
            };
        }
        let Some(frozen) = text.flatten().and_then(|text| {
            engram_verification_record_frozen_text(&run_dir, &registration.run_id, &text)
        }) else {
            return pending(EngramVerificationRecordPending::BodyUnreadable);
        };
        let rebuilt = match inputs() {
            Ok((request, results)) => match engram_verification_record_try_build_body(
                registration,
                &request,
                &results,
                Some(&frozen.body.input),
            ) {
                Ok(body) => Some(body),
                Err(Invalid(_)) => None,
            },
            // Results that cannot be read just now are read again on a later
            // tick; only readable inputs can show the body is not the host's.
            Err(Prepared::Waiting) => return Prepared::Waiting,
            Err(_) => None,
        };
        if rebuilt.as_ref() != Some(&frozen.body) {
            return pending(EngramVerificationRecordPending::BodyMismatch);
        }
        if !engram_verification_record_digest_answers(&body_digest, &frozen.body) {
            return pending(EngramVerificationRecordPending::AcknowledgedBodyChanged);
        }
        if let Err(why) = engram_verification_record_receipt_check(&frozen.body, &receipt) {
            return pending(EngramVerificationRecordPending::ReceiptMismatch {
                detail: why.to_owned(),
            });
        }
        return Prepared::ReceiptHeld { frozen, receipt };
    }
    let (request, results) = match inputs() {
        Ok(inputs) => inputs,
        Err(prepared) => return prepared,
    };
    let stages = engram_verification_record_registration_unclassified_stages(
        registration,
        &request,
        &results,
    );
    let refusal = if stages.is_empty() {
        engram_verification_record_producer_refusal(registration, &results)
    } else {
        Some(EngramVerificationRecordPending::UnclassifiedStages { stages })
    };
    if let Some(reason) = refusal {
        return pending(reason);
    }
    // A retained body that cannot be read just now is read again later: built
    // without its retained input, the record could look like another body.
    let Ok(retained_text) = engram_verification_record_body_text(&run_dir) else {
        return Prepared::Waiting;
    };
    if matches!(
        registration.verification_record,
        Some(TestRunVerificationAck::BindingRetry { .. })
    ) && retained_text.is_none()
    {
        return pending(EngramVerificationRecordPending::BodyUnreadable);
    }
    let retained = retained_text.as_ref().and_then(|text| {
        text.as_deref().and_then(|text| {
            engram_verification_record_frozen_text(&run_dir, &registration.run_id, text)
        })
    });
    let built = engram_verification_record_try_build_body(
        registration,
        &request,
        &results,
        retained.as_ref().map(|frozen| &frozen.body.input),
    )
    .and_then(|body| {
        let text = engram_verification_record_text(&body)?;
        Ok((body, text))
    });
    let (rebuilt, rebuilt_text) = match built {
        Ok(built) => built,
        Err(Invalid(detail)) => {
            let changes = registration
                .declared_native
                .as_ref()
                .zip(registration.declared_terminal.as_ref())
                .and_then(|(start, terminal)| {
                    terminal.source.as_ref().map(|after| {
                        engram_source_id_differences(&start.source.source_id, &after.source_id)
                    })
                });
            if let Some(changes) = changes.filter(|changes| {
                !changes.is_empty() && engram_source_id_change_detail(changes) == detail
            }) {
                return pending(EngramVerificationRecordPending::SourceChanged { detail, changes });
            }
            return pending(EngramVerificationRecordPending::BodyNotBuilt { detail });
        }
    };
    // The body this look already read, or the one it writes now: one read
    // of the frozen body per look, so no second read can fail after the
    // first succeeded.
    let body_path = run_dir.join(ENGRAM_VERIFICATION_RECORD_BODY_FILE);
    let text = match retained_text {
        Some(text) => text,
        None => {
            if engram_verification_record_write(&body_path, rebuilt_text.as_bytes()).is_err() {
                return pending(EngramVerificationRecordPending::PersistFailed);
            }
            Some(rebuilt_text)
        }
    };
    let Some((record, body)) = text.as_deref().and_then(engram_verification_record_parse) else {
        return pending(EngramVerificationRecordPending::BodyUnreadable);
    };
    if body != rebuilt {
        return pending(EngramVerificationRecordPending::BodyMismatch);
    }
    if let Some(TestRunVerificationAck::BindingRetry { body_digest, .. }) =
        &registration.verification_record
        && !engram_verification_record_digest_answers(body_digest, &body)
    {
        return pending(EngramVerificationRecordPending::AcknowledgedBodyChanged);
    }
    Prepared::Ready(EngramVerificationRecordFrozen {
        run_dir: run_dir.clone(),
        run_id: registration.run_id.clone(),
        record,
        body,
    })
}

/// A purely local disposition shared by direct sends and the retry tick. The
/// tick checks it before resolving a route; held receipts bypass it entirely.
pub(super) fn engram_verification_record_retire_legacy(
    frozen: &EngramVerificationRecordFrozen,
) -> Option<EngramVerificationRecordStep> {
    if !matches!(
        frozen.body.input,
        EngramVerificationRecordInput::Commit { .. }
    ) {
        return None;
    }
    let detail = "legacy_source_input_retired: retained commit input is not sent; any earlier producer outcome is unchanged".to_owned();
    eprintln!(
        "engram> run={} verification record not settled: {detail}",
        frozen.run_id
    );
    engram_verification_record_set_progress(
        &frozen.run_dir,
        &frozen.run_id,
        EngramVerificationRecordProgress::Rejected {
            detail: detail.clone(),
        },
    );
    Some(EngramVerificationRecordStep::Rejected(detail))
}
