// Keeping what the host observed on the run's registration and settling a
// receipt: the send step and acknowledgment kept on the registration, the
// route of the initiating session's connection, matching a run's own
// launch observation, and handing the receipt's records to the shared
// association settlement (src/test_run/evidence.rs). New file, split from
// engram_verification_record.rs.

use crate::claude::EngramObservationProvenance;
use crate::engram::host_adapter::{EngramExecutionObservationInput, EngramTransportErrorKind};
use crate::engram::unadmitted::ReceivedCheckNotice;
use crate::engram::verification_record::body::{
    EngramVerificationRecordBody, EngramVerificationRecordReceipt,
};
use crate::engram::verification_record::progress::{
    EngramVerificationRecordAssociation, EngramVerificationRecordPending,
    EngramVerificationRecordRoute, EngramVerificationRecordStep, TestRunVerificationAck,
    engram_verification_record_body_digest,
};
use crate::engram::verification_record::send::engram_verification_record_producers;
use crate::engram::verification_record::tick::ENGRAM_VERIFICATION_RECORD_TICK_BUDGET;
use crate::state::{AppState, StateInner};
use crate::test_run::test_run_path_key;
use crate::test_run::{
    TestRunCausalBinding, TestRunCommandObservation, TestRunEvidenceAssociation,
    TestRunRegistration, test_run_runtime_identity,
};
use crate::wire::SessionStatus;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Whether the observation `row` is this registered run's own launch.
pub(crate) fn engram_verification_record_row_matches(
    row: &TestRunCommandObservation,
    registration: &TestRunRegistration,
) -> bool {
    registration.permits_execution(&row.execution_id)
        && row.summary.owner_session_id.as_deref()
            == Some(registration.initiating_session_id.as_str())
        && row.artifact.as_ref().is_some_and(|artifact| {
            artifact.run_id == registration.run_id
                && test_run_path_key(&artifact.run_directory)
                    == test_run_path_key(&registration.run_directory)
                && artifact.request_identity.as_ref() == Some(&registration.request_identity)
        })
}

/// An attached artifact or outstanding provider output can still settle
/// a receipt. Monitoring state and the run's own exit do not close output.
pub(crate) fn engram_verification_record_unassociable_locked(
    inner: &StateInner,
    registration: &TestRunRegistration,
) -> Option<String> {
    let observations = &inner.test_run_observations;
    if observations
        .index()
        .artifact_run(&registration.run_id)
        .next()
        .is_some()
    {
        return None;
    }
    let session_id = registration.initiating_session_id.as_str();
    let Some(index) = inner.find_session_index(session_id) else {
        return Some(
            "its initiating session is gone, so no launch observation of it can carry the records"
                .to_owned(),
        );
    };
    let record = &inner.sessions[index];
    let runtime = test_run_runtime_identity(record, &EngramObservationProvenance::Ambient);
    let worktree = test_run_path_key(&registration.worktree);
    if runtime.is_none() {
        return Some(
            "the initiating session has no current provider runtime to report launcher output"
                .into(),
        );
    }
    {
        // An ACP start can acquire both its command and cwd on a later
        // description while its turn is still live. Entries left behind by a
        // finished turn or on an idle session cannot describe a new launch.
        if inner
            .test_runs
            .unclassified_commands
            .values()
            .any(|pending| {
                pending.origin.session_id == session_id
                    && pending.origin.runtime_identity == runtime
                    && pending.origin.turn_generation == record.active_turn_generation
                    && matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    )
            })
            || record.pending_launcher_outputs.keys().any(|id| {
                observations.get(id).is_some_and(|row| {
                    row.runtime_identity == runtime
                        && row.artifact.is_none()
                        && test_run_path_key(&row.summary.worktree) == worktree
                })
            })
        {
            return None;
        }
    }
    if record.pending_launcher_outputs.keys().any(|id| {
        observations.get(id).is_some_and(|row| {
            row.runtime_identity != runtime && test_run_path_key(&row.summary.worktree) == worktree
        })
    }) {
        return Some(
            "the launch belongs to an earlier runtime that cannot report its output".into(),
        );
    }
    Some("no matching run directory was reported and none is still open for launcher or background task output in this worktree".into())
}

impl AppState {
    /// Keeps what one send step observed on the run's registration: a
    /// received receipt, a rejection, or a definitive binding wait. Other
    /// pending steps keep their reason in memory only.
    pub(crate) fn note_engram_verification_record_step(
        &self,
        registration: &TestRunRegistration,
        step: &EngramVerificationRecordStep,
    ) {
        self.note_engram_verification_record_look(
            &registration.run_id,
            match step {
                EngramVerificationRecordStep::Pending(reason) => Some(reason.clone()),
                EngramVerificationRecordStep::BindingDeferred { field, .. } => {
                    Some(EngramVerificationRecordPending::BindingDeferred { field: *field })
                }
                _ => None,
            },
        );
        let ack = match step {
            EngramVerificationRecordStep::BindingDeferred { field, body_digest } => {
                TestRunVerificationAck::BindingRetry {
                    wait: Some(*field),
                    body_digest: body_digest.clone(),
                }
            }
            EngramVerificationRecordStep::Received { body, receipt } => {
                TestRunVerificationAck::Received {
                    receipt: receipt.clone(),
                    body_digest: engram_verification_record_body_digest(body),
                }
            }
            EngramVerificationRecordStep::Rejected(detail) => TestRunVerificationAck::Rejected {
                detail: detail.clone(),
                producer_body_digest: None,
            },
            EngramVerificationRecordStep::ProducerRejected {
                detail,
                body_digest,
            } => TestRunVerificationAck::Rejected {
                detail: detail.clone(),
                producer_body_digest: Some(body_digest.clone()),
            },
            EngramVerificationRecordStep::Pending(_) => return,
        };
        self.note_engram_verification_record_ack(registration, ack);
    }

    /// Keeps `ack`, which the host itself observed, on `registration`'s row
    /// in state under the state lock, and persists it with the registrations.
    /// Only the sender's own observations come here: a receipt it received
    /// and checked, a settlement read back durable, or a refusal. A received
    /// receipt never replaces a finished record, and a row that is gone or is
    /// no longer this run's is left alone.
    pub(crate) fn note_engram_verification_record_ack(
        &self,
        registration: &TestRunRegistration,
        ack: TestRunVerificationAck,
    ) {
        self.note_engram_verification_record_ack_presenting(registration, ack, None);
    }

    /// `note_engram_verification_record_ack`, presenting `notice` to the
    /// requesting session under the same lock once the ack is written
    /// (`AppState::present_settled_receipt_locked`).
    pub(crate) fn note_engram_verification_record_ack_presenting(
        &self,
        registration: &TestRunRegistration,
        ack: TestRunVerificationAck,
        notice: Option<ReceivedCheckNotice>,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        self.note_engram_verification_record_ack_locked(&mut inner, registration, ack, notice);
    }

    pub(super) fn note_engram_verification_record_ack_locked(
        &self,
        inner: &mut StateInner,
        registration: &TestRunRegistration,
        ack: TestRunVerificationAck,
        notice: Option<ReceivedCheckNotice>,
    ) -> bool {
        let changes = inner.test_run_registrations.get(&registration.run_id).is_some_and(|row| {
            row.request_identity == registration.request_identity
                && row.run_directory == registration.run_directory
                && row.verification_record.as_ref() != Some(&ack)
                && (!matches!(ack, TestRunVerificationAck::Unassociated { .. }) || matches!(row.verification_record, Some(TestRunVerificationAck::Received { .. })))
                && (!matches!(ack, TestRunVerificationAck::BindingRetry { .. })
                    || matches!(row.verification_record, None | Some(TestRunVerificationAck::BindingRetry { .. })))
                && !(matches!(ack, TestRunVerificationAck::Received { .. })
                    && matches!(
                        row.verification_record,
                        Some(TestRunVerificationAck::Settled { .. }
                            | TestRunVerificationAck::Unassociated { .. }
                            | TestRunVerificationAck::Rejected { .. }
                            | TestRunVerificationAck::LocalUnclassified { .. })
                    ))
                // A binding wait or receipt remains associated with its original body.
                && !row
                    .verification_record
                    .as_ref()
                    .and_then(TestRunVerificationAck::frozen_body_digest)
                    .zip(ack.frozen_body_digest())
                    .is_some_and(|(held, new)| held != new)
        });
        if !changes {
            return false;
        }
        if !matches!(
            ack,
            TestRunVerificationAck::Received { .. } | TestRunVerificationAck::BindingRetry { .. }
        ) {
            // When it became final, for a run wait on a run the index has not
            // listed (test_run/waits.rs).
            let generation = inner.test_run_scan_generation;
            inner
                .test_run_record_final_at_scan
                .entry(registration.run_id.clone())
                .or_insert(generation);
            // A received record held the run against compaction
            // (test_run/compaction.rs): select again now that it is final.
            inner.test_runs.compaction_examined_revision = None;
        }
        let prior_ack = inner
            .test_run_registrations
            .get(&registration.run_id)
            .and_then(|row| row.verification_record.clone());
        inner
            .test_run_registrations
            .update(&registration.run_id, |row| {
                row.verification_record = Some(ack)
            });
        if let Some(mut notice) = notice {
            AppState::present_settled_receipt_locked(inner, &mut notice);
        }
        match self.persist_internal_locked(inner) {
            Ok(()) => {
                self.clear_unpersisted_verification_ack_overrides_and_publish_locked(
                    inner,
                    &registration.run_id,
                );
            }
            Err(error) => {
                inner
                    .unpersisted_verification_ack_overrides
                    .lock()
                    .expect("unpersisted verification ack overrides mutex poisoned")
                    .entry(registration.run_id.clone())
                    .or_insert(prior_ack);
                eprintln!(
                    "engram> run={} verification record outcome not persisted: {error:#}",
                    registration.run_id
                );
            }
        }
        true
    }

    /// `engram_verification_record_route_until` within one tick's budget.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn engram_verification_record_route(
        &self,
        registration: &TestRunRegistration,
    ) -> std::result::Result<EngramVerificationRecordRoute, EngramVerificationRecordPending> {
        let deadline = self.engram_budget_clock().now() + ENGRAM_VERIFICATION_RECORD_TICK_BUDGET;
        self.engram_verification_record_route_until(registration, deadline)
    }

    /// The initiating session's ordinary work connection, never the owning
    /// session's or a reader's. Verify the registration's exact store and
    /// the serving child's work-session identity/capabilities. No control
    /// token, naming bind or admission recovery is needed or changed.
    /// Engram validates the registration's own work binding independently.
    /// Every call and the returned route stay inside `deadline`.
    pub(super) fn engram_verification_record_route_until(
        &self,
        registration: &TestRunRegistration,
        deadline: std::time::Instant,
    ) -> std::result::Result<EngramVerificationRecordRoute, EngramVerificationRecordPending> {
        let session_id = registration.initiating_session_id.as_str();
        let target = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if inner.find_session_index(session_id).is_none() {
                return Err(EngramVerificationRecordPending::InitiatingSessionGone);
            }
            let target = Self::engram_source_root_target_locked(&inner, session_id)
                .ok()
                .flatten()
                .ok_or(EngramVerificationRecordPending::NoConnection)?;
            if registration.authority_store.is_none()
                || target.settings.authority_store_key.as_ref()
                    != registration.authority_store.as_ref()
            {
                return Err(EngramVerificationRecordPending::StoreChanged);
            }
            target
        };
        // What is left of `deadline` for one call; none is started without.
        let timeout_left = || {
            let left = deadline.saturating_duration_since(target.budget_clock.now());
            if left.is_zero() {
                return Err(EngramVerificationRecordPending::TransportFailed {
                    error_kind: format!("{:?}", EngramTransportErrorKind::Deadline),
                });
            }
            Ok(target.settings.call_timeout().min(left))
        };
        target
            .adapter
            .read_work_session(
                &target.connection,
                registration
                    .authority_store
                    .as_ref()
                    .expect("checked store"),
                timeout_left()?,
            )
            .map_err(|error| EngramVerificationRecordPending::TransportFailed {
                error_kind: format!("{:?}", error.kind),
            })?;
        Ok(EngramVerificationRecordRoute {
            adapter: Arc::clone(&target.adapter),
            connection: target.connection.clone(),
            timeout: timeout_left()?,
        })
    }

    /// A valid receipt's records reach the run's own launch observations:
    /// each test check's producer is associated with them, unsettled, and
    /// the shared settlement fills the records in, as for a checkpoint
    /// receipt, but with no checkpoint or cursor. Returns the run's own
    /// launch rows as they now stand when each carries every record the
    /// receipt names for a test check; none while no row of the run carries
    /// its artifact (it attaches once the launcher exits).
    pub(crate) fn settle_engram_verification_record(
        &self,
        registration: &TestRunRegistration,
        body: &EngramVerificationRecordBody,
        receipt: &EngramVerificationRecordReceipt,
    ) -> EngramVerificationRecordAssociation {
        let (Some(store), Some(binding)) = (
            registration.authority_store.as_ref(),
            registration.work_binding.as_ref(),
        ) else {
            return EngramVerificationRecordAssociation::NoLaunchRow;
        };
        let producers = engram_verification_record_producers(&registration.run_id, body);
        let records: HashMap<&str, &String> = receipt
            .verifications
            .iter()
            .map(|verification| (verification.stage.as_str(), &verification.record_id))
            .collect();
        // The records the receipt names for the producers: each must end on
        // the run's own launch row before the record is settled.
        let expected: Vec<(&str, &String)> = producers
            .iter()
            .filter_map(|(stage, producer)| {
                records
                    .get(stage.as_str())
                    .map(|record_id| (producer.observation_id.as_str(), *record_id))
            })
            .collect();
        if expected.is_empty() {
            // Nothing of this run is associated with a launch row.
            return EngramVerificationRecordAssociation::Associated(Vec::new());
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let keys: Vec<String> = inner
            .test_run_observations
            .index()
            .artifact_run(&registration.run_id)
            .cloned()
            .collect();
        let mut changed = BTreeMap::new();
        for key in &keys {
            let attached = inner.test_run_observations.update(key, |row| {
                if !engram_verification_record_row_matches(row, registration) {
                    return None;
                }
                let mut attached = false;
                for (_, producer) in &producers {
                    if row.evidence.iter().any(|association| {
                        association.producer_observation_id == producer.observation_id
                            && &association.store == store
                            && &association.binding == binding
                    }) {
                        continue;
                    }
                    let Some(source_basis) = producer.source_basis.clone() else {
                        continue;
                    };
                    row.validated_unbound = false;
                    row.final_unbound_proof = None;
                    row.evidence.push(TestRunEvidenceAssociation {
                        store: store.clone(),
                        binding: binding.clone(),
                        source_basis,
                        producer_observation_id: producer.observation_id.clone(),
                        action_fingerprint: producer.action_fingerprint.clone(),
                        reported_outcome: producer.outcome,
                        verification_record_id: None,
                        checkpoint_id: None,
                        confirmed_cursor: None,
                        lifecycle_read: None,
                    });
                    attached = true;
                }
                attached.then(|| row.clone())
            });
            if let Some(Some(row)) = attached {
                changed.insert(row.execution_id.clone(), row);
            }
        }
        let mut settlements =
            HashMap::<&str, Vec<(&EngramExecutionObservationInput, &String)>>::new();
        for (stage, producer) in &producers {
            if let Some(record_id) = records.get(stage.as_str()) {
                settlements
                    .entry(producer.observation_id.as_str())
                    .or_default()
                    .push((producer, *record_id));
            }
        }
        for row in Self::settle_test_run_producer_records_locked(
            &mut inner,
            settlements,
            store,
            binding,
            registration
                .causal_binding
                .as_ref()
                .map(TestRunCausalBinding::execution_id),
        ) {
            changed.insert(row.execution_id.clone(), row);
        }
        self.persist_test_run_evidence_batch_locked(
            &mut inner,
            changed.into_values().collect(),
            Vec::new(),
        );
        let rows: Vec<TestRunCommandObservation> = keys
            .iter()
            .filter_map(|key| inner.test_run_observations.get(key))
            .filter(|row| engram_verification_record_row_matches(row, registration))
            .filter(|row| {
                expected.iter().all(|(observation_id, record_id)| {
                    row.evidence.iter().any(|association| {
                        association.producer_observation_id == *observation_id
                            && &association.store == store
                            && &association.binding == binding
                            && association.verification_record_id.as_ref() == Some(*record_id)
                    })
                })
            })
            .cloned()
            .collect();
        if rows.is_empty() {
            EngramVerificationRecordAssociation::NoLaunchRow
        } else {
            EngramVerificationRecordAssociation::Associated(rows)
        }
    }
}
