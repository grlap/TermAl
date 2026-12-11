// Sending a frozen record over the initiating session's connection and
// reading the answer: the definite refusals, the detail kept for one, what
// may be disclosed as a producer rejection, and the source basis and
// producer observations of a run's checks. New file, split from
// engram_verification_record.rs.

use crate::engram::host_adapter::EngramVerificationRecordSupport;
use crate::engram::host_adapter::{
    EngramEffect, EngramExecutionObservationInput, EngramExecutionOutcome,
    EngramExecutionSourceBasis, EngramTransportErrorKind, parse_engram_result, sha256_hex,
};
use crate::engram::named_root::EngramSourceRootState;
use crate::engram::verification_record::body::{
    EngramVerificationRecordBody, EngramVerificationRecordCheckKind,
    EngramVerificationRecordCheckOutcome, EngramVerificationRecordInput,
    EngramVerificationRecordReceipt,
};
use crate::engram::verification_record::files::engram_verification_record_set_progress;
use crate::engram::verification_record::prepare::engram_verification_record_retire_legacy;
use crate::engram::verification_record::progress::{
    EngramVerificationBindingRefusal, EngramVerificationRecordFrozen, EngramVerificationRecordLink,
    EngramVerificationRecordPending, EngramVerificationRecordProgress,
    EngramVerificationRecordStep, TestRunVerificationAck, engram_verification_record_body_digest,
};
use crate::engram::verification_record::receipt::{
    engram_verification_record_receipt_check, engram_verification_record_request,
};

/// Engram's refusals of the record itself: the producer's own refusal and a
/// request it cannot decode or validate. Only these are final; any other
/// remote code, known transient or unknown, leaves the record pending and the
/// same frozen body goes again under the same key.
const ENGRAM_VERIFICATION_RECORD_DEFINITE_REFUSALS: &[&str] =
    &["verification_record_refused", "invalid_request"];

/// Sends current input when its connection supports the operation. Retired
/// input rejects locally; missing capability/link leaves current input pending.
#[cfg(test)]
pub(crate) fn engram_verification_record_send(
    frozen: EngramVerificationRecordFrozen,
    link: std::result::Result<EngramVerificationRecordLink<'_>, EngramVerificationRecordPending>,
) -> EngramVerificationRecordStep {
    engram_verification_record_send_reporting_dispatch(frozen, link, &mut false)
}

pub(super) fn engram_verification_record_send_reporting_dispatch(
    frozen: EngramVerificationRecordFrozen,
    link: std::result::Result<EngramVerificationRecordLink<'_>, EngramVerificationRecordPending>,
    may_have_dispatched: &mut bool,
) -> EngramVerificationRecordStep {
    if let Some(retired) = engram_verification_record_retire_legacy(&frozen) {
        return retired;
    }
    let pending = |reason: EngramVerificationRecordPending| {
        engram_verification_record_set_progress(
            &frozen.run_dir,
            &frozen.run_id,
            EngramVerificationRecordProgress::Pending {
                reason: reason.clone(),
            },
        );
        EngramVerificationRecordStep::Pending(reason)
    };
    let rejected = |detail: String, producer_body_digest: Option<String>| {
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
        match producer_body_digest {
            Some(body_digest) => EngramVerificationRecordStep::ProducerRejected {
                detail,
                body_digest,
            },
            None => EngramVerificationRecordStep::Rejected(detail),
        }
    };
    let link = match link {
        Ok(link) => link,
        Err(reason) => return pending(reason),
    };
    let support = link
        .adapter
        .verification_record_route_support(link.connection);
    if !support.is_supported() {
        return pending(EngramVerificationRecordPending::CapabilityUnsupported { support });
    }
    // Engram validates both command labels before association. Refuse the
    // original command explicitly rather than changing its text/fingerprint.
    const COMMAND_LIMIT: usize = 8192;
    for (field, command) in std::iter::once(("run.command".to_owned(), &frozen.body.run.command))
        .chain(
            frozen
                .body
                .checks
                .iter()
                .enumerate()
                .map(|(index, check)| (format!("checks[{index}].command"), &check.command)),
        )
    {
        if command.len() > COMMAND_LIMIT {
            return rejected(
                format!(
                    "verification_command_too_long: {field} has {} UTF-8 bytes; Engram limit is {COMMAND_LIMIT} bytes",
                    command.len()
                ),
                None,
            );
        }
    }
    let request = engram_verification_record_request(&frozen);
    let reply = link
        .adapter
        .request(link.connection, &request, link.timeout);
    *may_have_dispatched = !reply
        .as_ref()
        .is_err_and(|error| error.request_never_sent || error.process_never_started);
    match reply {
        Ok(value) => {
            let receipt = match parse_engram_result::<EngramVerificationRecordReceipt>(value) {
                Ok(receipt) => receipt,
                Err(_) => return rejected("the receipt is unreadable".to_owned(), None),
            };
            if let Err(why) = engram_verification_record_receipt_check(&frozen.body, &receipt) {
                return rejected(why.to_owned(), None);
            }
            // Held beside the run before anything else, so no later look
            // sends again; marked settled only once its records reached the
            // run's associations durably
            // (`AppState::complete_engram_verification_record`).
            engram_verification_record_set_progress(
                &frozen.run_dir,
                &frozen.run_id,
                EngramVerificationRecordProgress::Received {
                    receipt: receipt.clone(),
                },
            );
            EngramVerificationRecordStep::Received {
                body: frozen.body,
                receipt,
            }
        }
        // A refusal from a child that no longer serves the connection (it was
        // respawned under the send) says nothing about this record: the
        // capability is read again before it is sent again.
        Err(error)
            if error.kind == EngramTransportErrorKind::Remote
                && !link
                    .adapter
                    .verification_record_route_support(link.connection)
                    .is_supported() =>
        {
            pending(EngramVerificationRecordPending::CapabilityUnsupported {
                support: EngramVerificationRecordSupport::NotRead,
            })
        }
        // Only the producer's two typed binding refusals authorize a wait.
        // They answer this body definitively and do not record it.
        Err(error)
            if error.kind == EngramTransportErrorKind::Remote
                && error.code.as_deref().is_some_and(|code| {
                    ENGRAM_VERIFICATION_RECORD_DEFINITE_REFUSALS.contains(&code)
                }) =>
        {
            let field = match (error.code.as_deref(), error.refused_field.as_deref()) {
                (Some("verification_record_refused"), Some("claim_live")) => {
                    Some(EngramVerificationBindingRefusal::ClaimLive)
                }
                (Some("verification_record_refused"), Some("root_bound")) => {
                    Some(EngramVerificationBindingRefusal::RootBound)
                }
                _ => None,
            };
            if let Some(field) = field {
                pending(EngramVerificationRecordPending::BindingDeferred { field });
                return EngramVerificationRecordStep::BindingDeferred {
                    field,
                    body_digest: engram_verification_record_body_digest(&frozen.body),
                };
            }
            rejected(
                engram_verification_record_refusal_detail(
                    error.code.as_deref(),
                    error.refused_field.as_deref(),
                ),
                Some(engram_verification_record_body_digest(&frozen.body)),
            )
        }
        // Any other answer, transient (a deadline, a busy or unavailable
        // control, a spent budget) or unknown to this host, says nothing
        // final about the record: it stays pending and the same frozen body
        // goes again under the same key.
        Err(error) if error.kind == EngramTransportErrorKind::Remote => {
            pending(EngramVerificationRecordPending::RemoteDeferred {
                code: error.code.clone().unwrap_or_else(|| "no code".to_owned()),
            })
        }
        Err(error) => pending(EngramVerificationRecordPending::TransportFailed {
            error_kind: format!("{:?}", error.kind),
        }),
    }
}

/// The detail kept for a definite refusal: Engram's code alone, which says
/// nothing private. A refusal of the record's claim binding also names its
/// usual cause and what avoids it, because the run cannot be credited again:
/// Engram refuses a record whose claim, fence or run moved after
/// registration, and a claim that lapsed and was taken again has a new fence.
pub(crate) fn engram_verification_record_refusal_detail(
    code: Option<&str>,
    field: Option<&str>,
) -> String {
    let refused = format!("Engram refused it: {}", code.unwrap_or("no code"));
    if field == Some("claim") {
        format!(
            "{refused} (field: claim): the claim was recovered under a new fence before the record \
             was sent, or it lapsed, a handoff of it was pending, or the claim or its run moved \
             after registration; keep the claim live until the record lands, and offer no handoff \
             of it until then"
        )
    } else {
        refused
    }
}

/// Only a definitive reply from Engram can be disclosed as a producer
/// rejection. The same host state also retains local terminal refusals.
pub(crate) fn engram_verification_rejected_by_producer(
    ack: Option<&TestRunVerificationAck>,
) -> bool {
    let Some(TestRunVerificationAck::Rejected {
        detail,
        producer_body_digest,
    }) = ack
    else {
        return false;
    };
    if producer_body_digest.is_some() {
        return true;
    }
    // The historical host record distinguished producer refusals only in its
    // detail. Using it for admission also requires a retained terminal.
    let Some(reason) = detail.strip_prefix("Engram refused it: ") else {
        return false;
    };
    let code = reason.split_once(" (").map_or(reason, |(code, _)| code);
    ENGRAM_VERIFICATION_RECORD_DEFINITE_REFUSALS.contains(&code)
}

/// The source basis of a run's checks in its original named root. Current
/// records retain the complete owner value. Historical commit records remain
/// readable, but cannot create new producer observations. Staged inputs also
/// supply no producer basis.
pub(crate) fn engram_verification_record_basis(
    body: &EngramVerificationRecordBody,
) -> Option<EngramExecutionSourceBasis> {
    let (source_id, source_revision) = match &body.input {
        EngramVerificationRecordInput::SourceId { source_id } => {
            (Some(source_id.clone()), String::new())
        }
        EngramVerificationRecordInput::Commit { .. }
        | EngramVerificationRecordInput::StagedTree { .. } => return None,
    };
    Some(EngramExecutionSourceBasis {
        source_id,
        workspace_id: body.registration.root.workspace_id.clone(),
        source_revision,
        source_root_generation: Some(body.registration.root.generation),
        source_root_state: Some(EngramSourceRootState::Named),
    })
}

/// The producer observation each recorded test check of `run_id` stands
/// for, with its stage: the observations a receipt's records settle.
pub(crate) fn engram_verification_record_producers(
    run_id: &str,
    body: &EngramVerificationRecordBody,
) -> Vec<(String, EngramExecutionObservationInput)> {
    let Some(basis) = engram_verification_record_basis(body) else {
        return Vec::new();
    };
    body.checks
        .iter()
        // Only the test checks the producer records a verification for.
        .filter(|check| {
            check.check_kind == EngramVerificationRecordCheckKind::Test
                && check.completed_at.is_some()
                && check.outcome != EngramVerificationRecordCheckOutcome::NotRun
        })
        .map(|check| {
            (
                check.stage.clone(),
                EngramExecutionObservationInput {
                    observation_id: sha256_hex(
                        format!("termal-run:{run_id}:{}", check.stage).as_bytes(),
                    ),
                    action_fingerprint: check.check_fingerprint.clone(),
                    effect: EngramEffect::Observe,
                    outcome: match check.outcome {
                        EngramVerificationRecordCheckOutcome::Passed => {
                            EngramExecutionOutcome::Succeeded
                        }
                        EngramVerificationRecordCheckOutcome::Failed => {
                            EngramExecutionOutcome::Failed
                        }
                        EngramVerificationRecordCheckOutcome::NotRun
                        | EngramVerificationRecordCheckOutcome::Indeterminate => {
                            EngramExecutionOutcome::Unknown
                        }
                    },
                    source_changed: false,
                    source_basis: Some(basis.clone()),
                    observed_at: check.completed_at.clone(),
                },
            )
        })
        .collect()
}
