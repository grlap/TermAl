// Parent recovery of an ended evaluator's retained write. The parent supplies
// only a delegation id; verdicts, source bytes, actor and attempt key all come
// from the durable submission. Uses the ordinary submission flight and writer.

use crate::acceptance::evaluation::{
    ACCEPTANCE_EVALUATION_SUBMISSION_SCHEMA_VERSION, AcceptanceEvaluationRunOutcome,
    acceptance_evaluation_args_identity, acceptance_evaluation_receipt_extract,
    bounded_acceptance_evaluation_receipt,
};
use crate::acceptance::evaluation_api::{
    ACCEPTANCE_EVALUATION_ALREADY_RECORDED_ERROR, ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR,
    AcceptanceEvaluationSubmissionInFlight, AcceptanceEvaluationSubmitAuthority,
    AcceptanceEvaluationSubmitResponse, acceptance_evaluation_host_target_locked,
    acquire_acceptance_evaluation_permit, run_acceptance_evaluation_submit,
    validate_acceptance_evaluation_command_size,
};
use crate::acceptance::source::{acceptance_source_replay_file, run_acceptance_source_payload};
use crate::api::{api_json_rejection, run_blocking_api};
use crate::delegation_mcp::{
    DelegationLongCall, TermalDelegationMcpBridge, termal_delegation_outcome_is_unknown,
    termal_delegation_unknown_outcome,
};
use crate::delegations::{delegation_is_terminal, find_parent_delegation_index_locked};
use crate::engram::host_adapter::engram_host_workdir;
use crate::engram::host_adapter::{EngramCliOutput, EngramConnectionConfig, EngramTransportError};
use crate::output::encoding::Json;
use crate::state::AppState;
use crate::turns::stamp_now;
use crate::wire::{
    AcceptanceEvaluationSubmission, ApiError, DelegationMode, DelegationWritePolicy,
    DurabilityPendingOperation,
};
use crate::work_visualizer::validate_work_read_target;
use anyhow::{Context, Result};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) const TERMAL_REPLAY_ACCEPTANCE_EVALUATION_TOOL_NAME: &str =
    "termal_replay_acceptance_evaluation";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReplayAcceptanceEvaluationRequest {
    pub(crate) delegation_id: String,
}

#[derive(Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum AcceptanceEvaluationReplayResponse {
    Recorded {
        #[serde(flatten)]
        submission: AcceptanceEvaluationSubmitResponse,
    },
    Refused {
        delegation_id: String,
        attempt_key: String,
        code: Option<String>,
        message: String,
        // A refused resend cannot prove that the original send did not commit.
        original_outcome_unknown: bool,
    },
}

fn acceptance_replay_durability_error(error: ApiError) -> ApiError {
    if error.is_enqueued_durability_deadline() {
        error.at_durability_boundary(DurabilityPendingOperation::AcceptanceEvaluationSubmission)
    } else {
        error
    }
}

pub(crate) fn acceptance_evaluation_replay_tool_definition() -> Value {
    json!({
        "name": TERMAL_REPLAY_ACCEPTANCE_EVALUATION_TOOL_NAME,
        "description": "Resend an ended evaluator's retained Unconfirmed acceptance submission once. Parent root only. Supply its delegationId, never verdicts or a new key. TermAl verifies the stored digest and sends the original payload, source and evaluator actor under the original attempt key. Recorded attempts refuse without another write. A timeout stays Unconfirmed; a typed refused resend also leaves the original outcome unknown. This creates no evaluator or new judgment.",
        "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
        "inputSchema": {"type": "object", "additionalProperties": false,
            "required": ["delegationId"], "properties": {
                "delegationId": {"type": "string", "minLength": 1, "maxLength": 160}
            }}
    })
}

impl TermalDelegationMcpBridge {
    pub(crate) fn tool_replay_acceptance_evaluation(&self, arguments: Value) -> Result<Value> {
        let request: ReplayAcceptanceEvaluationRequest = serde_json::from_value(arguments)
            .context("invalid acceptance evaluation replay request")?;
        self.post_long_call(
            DelegationLongCall::EvaluationSubmit,
            &format!("/api/sessions/{}/acceptance-evaluation-replay", self.serving_session_id),
            &json!({"delegationId": request.delegation_id}),
        ).map_err(|error| {
            if termal_delegation_outcome_is_unknown(&error) {
                return termal_delegation_unknown_outcome(&error, format!(
                    "the retained evaluation replay outcome is unknown; inspect the delegation's stored submission before another request: {error}"
                ));
            }
            error
        })
    }
}

impl AppState {
    fn replay_acceptance_evaluation(
        &self,
        parent: &str,
        request: ReplayAcceptanceEvaluationRequest,
    ) -> Result<AcceptanceEvaluationReplayResponse, ApiError> {
        let cwd = self.engram_host_launch_workdir();
        self.replay_acceptance_evaluation_with_runner(
            parent,
            request,
            |connection, args, timeout| {
                run_acceptance_evaluation_submit(connection, args, timeout, &cwd)
            },
        )
    }

    pub(crate) fn replay_acceptance_evaluation_with_runner(
        &self,
        parent: &str,
        request: ReplayAcceptanceEvaluationRequest,
        run: impl Fn(
            &EngramConnectionConfig,
            &[String],
            Duration,
        ) -> std::result::Result<EngramCliOutput, EngramTransportError>,
    ) -> Result<AcceptanceEvaluationReplayResponse, ApiError> {
        if request.delegation_id.is_empty() || request.delegation_id.len() > 160 {
            return Err(ApiError::bad_request("invalid replay delegationId"));
        }
        // Acquire the same guard as child submission and requester follow-up.
        // No tracker or filesystem IO occurs under this lock. Declare the
        // parent window pin before `_flight` so the hydrated window stays
        // resident across `_flight`'s drop when it refreshes the parent card.
        let _parent_window_pin;
        let (authority, mut target, written, digest, original, earlier, _flight) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let parent_record = inner
                .find_session_index(parent)
                .map(|i| &inner.sessions[i])
                .filter(|r| !r.hidden && r.is_local_session())
                .ok_or_else(|| ApiError::conflict("acceptance_replay_parent_unavailable"))?;
            if parent_record.session.parent_delegation_id.is_some()
                || AppState::engram_session_has_child_binding_shape_locked(&inner, parent)
            {
                return Err(ApiError::conflict("acceptance_replay_requires_parent_root"));
            }
            let index =
                find_parent_delegation_index_locked(&inner, parent, &request.delegation_id)?;
            let delegation = &inner.delegations[index];
            if delegation.mode != DelegationMode::Evaluator
                || !matches!(delegation.write_policy, DelegationWritePolicy::ReadOnly)
                || !delegation_is_terminal(delegation.status)
            {
                return Err(ApiError::conflict(
                    "acceptance_replay_requires_ended_evaluator",
                ));
            }
            if inner
                .acceptance_evaluation_submissions_in_flight
                .contains_key(&request.delegation_id)
                || inner
                    .delegation_followup_admissions
                    .contains_key(&request.delegation_id)
            {
                return Err(ApiError::conflict("acceptance_replay_in_progress"));
            }
            let evaluation = delegation
                .acceptance_evaluation
                .as_deref()
                .ok_or_else(|| ApiError::conflict("acceptance_replay_missing_target"))?;
            if matches!(
                evaluation.submission,
                AcceptanceEvaluationSubmission::Recorded { .. }
            ) {
                return Err(ApiError::conflict(
                    ACCEPTANCE_EVALUATION_ALREADY_RECORDED_ERROR,
                ));
            }
            let AcceptanceEvaluationSubmission::Unconfirmed {
                payload_digest,
                original,
                reason,
                ..
            } = &evaluation.submission
            else {
                return Err(ApiError::conflict(
                    "acceptance_replay_requires_unconfirmed_submission",
                ));
            };
            if evaluation
                .attempt_history
                .as_ref()
                .and_then(|h| h.prepared_brief.as_ref())
                .is_some()
            {
                return Err(ApiError::conflict("acceptance_replay_brief_in_progress"));
            }
            if original.args.is_empty() || original.digest()? != *payload_digest {
                return Err(ApiError::conflict(
                    "acceptance_replay_payload_digest_mismatch",
                ));
            }
            if original.args.get(4) != Some(&delegation.child_session_id)
                || original
                    .args
                    .windows(2)
                    .filter(|pair| pair[0] == "--attempt")
                    .map(|pair| &pair[1])
                    .collect::<Vec<_>>()
                    != vec![&evaluation.attempt_key]
            {
                return Err(ApiError::conflict(
                    "acceptance_replay_original_identity_mismatch",
                ));
            }
            let target = acceptance_evaluation_host_target_locked(&inner, parent)?;
            if evaluation.store.as_ref() != Some(&target.store) {
                return Err(ApiError::conflict(
                    ACCEPTANCE_EVALUATION_STORE_CHANGED_ERROR,
                ));
            }
            let authority = AcceptanceEvaluationSubmitAuthority {
                delegation_id: request.delegation_id.clone(),
                target: evaluation.clone(),
            };
            let written = delegation.clone();
            let digest = payload_digest.clone();
            let original = original.clone();
            let earlier = reason.clone();
            let flight = AcceptanceEvaluationSubmissionInFlight::admit_locked(
                self,
                &mut inner,
                &request.delegation_id,
            )
            .ok_or_else(|| ApiError::conflict("acceptance_replay_in_progress"))?;
            // Release refreshes the terminal result only after the durable ACK.
            // Failed/refused resends retain their existing unavailable result.
            if let Some(refresh) = inner
                .acceptance_evaluation_submissions_in_flight
                .get_mut(&request.delegation_id)
            {
                *refresh = true;
            }
            (
                authority, target, written, digest, original, earlier, flight,
            )
        };
        // Keep parent presentation-card hydration best-effort so a concurrent
        // parent mutation (409) or history read failure never blocks a
        // validated acceptance evaluation resend.
        _parent_window_pin = match self.hydrate_cold_session_window(parent) {
            Ok(pin) => Some(pin),
            Err(err) => {
                eprintln!(
                    "acceptance replay> proceeding without parent transcript hydration for `{parent}`: {}",
                    err.message
                );
                None
            }
        };
        self.retire_legacy_acceptance_submission(&authority)
            .map_err(acceptance_replay_durability_error)?;
        validate_work_read_target(&target)?;
        self.confirm_acceptance_evaluation_submission_durable_classified(&authority, &written)
            .map_err(acceptance_replay_durability_error)?;
        let (actor, context) = acceptance_evaluation_args_identity(&original.args)
            .ok_or_else(|| ApiError::conflict("acceptance_replay_original_identity_unavailable"))?;
        target.connection.actor_id = actor;
        target.connection.actor_context = context;
        target.connection.session_id = original.args[4].clone();
        validate_acceptance_evaluation_command_size(&target.connection, &original.args)
            .map_err(|_| ApiError::conflict(
                "the saved evaluation command exceeds this host's command-line capacity; retain the original payload and inspect the task in the tracker before recovery on another host"
            ))?;
        let directory = engram_host_workdir(self.persistence_path.as_ref())
            .map_err(|_| ApiError::internal("evaluation source storage is unavailable"))?
            .join("evaluation-sources");
        let file = acceptance_source_replay_file(&original, &digest, None, &directory)?;
        // Exactly one send. The original unknown send already consumed the
        // first attempt; this request is its supported identical resend.
        let receipt = match run_acceptance_source_payload(
            &target.connection,
            &original,
            file.as_ref(),
            &run,
        ) {
            AcceptanceEvaluationRunOutcome::Receipt(receipt) => receipt,
            AcceptanceEvaluationRunOutcome::Refused { code, message, .. } => {
                self.keep_acceptance_evaluation_unconfirmed(
                    &authority,
                    digest,
                    original,
                    Some(&earlier),
                    &format!("the identical resend was refused: {message}"),
                );
                return Ok(AcceptanceEvaluationReplayResponse::Refused {
                    delegation_id: authority.delegation_id,
                    attempt_key: authority.target.attempt_key,
                    code,
                    message,
                    original_outcome_unknown: true,
                });
            }
            AcceptanceEvaluationRunOutcome::Unknown(detail)
            | AcceptanceEvaluationRunOutcome::NeverStarted(detail)
            | AcceptanceEvaluationRunOutcome::Locked(detail) => {
                let reason = self.keep_acceptance_evaluation_unconfirmed(
                    &authority,
                    digest,
                    original,
                    Some(&earlier),
                    &detail,
                );
                return Err(ApiError::bad_gateway(format!(
                    "acceptance_replay_unconfirmed: the original write outcome remains unknown: {reason}"
                )));
            }
        };
        let recorded_at = stamp_now();
        self.settle_open_acceptance_evaluation_submission_classified(
            &authority,
            AcceptanceEvaluationSubmission::Recorded {
                receipt: acceptance_evaluation_receipt_extract(&receipt),
                recorded_at: recorded_at.clone(),
            },
        )
        .map_err(|mut error| {
            if error.is_enqueued_durability_deadline() {
                return acceptance_replay_durability_error(error);
            }
            error.message = format!(
                "the tracker answered with a receipt, but TermAl could not confirm it persisted; replay the same delegation unchanged to recover its receipt: {}",
                error.message
            );
            error
        })?;
        if let Some(file) = &file {
            file.terminal();
        }
        let (receipt, receipt_truncated) = bounded_acceptance_evaluation_receipt(receipt);
        Ok(AcceptanceEvaluationReplayResponse::Recorded {
            submission: AcceptanceEvaluationSubmitResponse {
                schema_version: ACCEPTANCE_EVALUATION_SUBMISSION_SCHEMA_VERSION,
                delegation_id: authority.delegation_id,
                work_ref: authority.target.work_ref,
                mode: authority.target.mode,
                attempt_key: authority.target.attempt_key,
                recorded_at,
                receipt,
                receipt_truncated,
            },
        })
    }
}

pub(crate) async fn replay_session_acceptance_evaluation(
    AxumPath(parent): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<ReplayAcceptanceEvaluationRequest>, JsonRejection>,
) -> Result<Json<AcceptanceEvaluationReplayResponse>, ApiError> {
    let Json(request) =
        request.map_err(|e| api_json_rejection("acceptance evaluation replay", e))?;
    let permit =
        acquire_acceptance_evaluation_permit(state.acceptance_evaluation_submit_permits.clone())?;
    run_blocking_api(move || {
        let _permit = permit;
        state
            .replay_acceptance_evaluation(&parent, request)
            .map(Json)
    })
    .await
}
