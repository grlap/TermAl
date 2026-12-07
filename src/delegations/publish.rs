// Publishing delegation deltas: lifecycle changes, the parent's card and the
// child's transcript, each as an SSE delta after its state change.
// Does not own the state changes themselves or the wait deltas (waits.rs).
// New file, split from delegations.rs.

use crate::delegations::result_view::delegation_result_summary;
use crate::delegations::{
    DelegationChildTranscriptDelta, DelegationLifecycleDelta, ParentDelegationCardDelta,
};
use crate::state::{AppState, StateInner};
use crate::wire::DeltaEvent;

impl AppState {
    pub(crate) fn publish_delegation_lifecycle_delta(
        &self,
        inner: &StateInner,
        revision: u64,
        delta: DelegationLifecycleDelta,
    ) {
        match delta {
            DelegationLifecycleDelta::Updated {
                delegation_id,
                status,
                updated_at,
                hold,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationUpdated {
                        revision,
                        delegation_id,
                        status,
                        updated_at,
                        hold,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
            DelegationLifecycleDelta::Completed {
                delegation_id,
                result,
                completed_at,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationCompleted {
                        revision,
                        delegation_id,
                        result: delegation_result_summary(&result),
                        completed_at,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
            DelegationLifecycleDelta::Failed {
                delegation_id,
                result,
                failed_at,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationFailed {
                        revision,
                        delegation_id,
                        result: delegation_result_summary(&result),
                        failed_at,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
            DelegationLifecycleDelta::Canceled {
                delegation_id,
                canceled_at,
                reason,
                parent_card_delta,
            } => {
                self.publish_delta_locked(
                    &inner,
                    DeltaEvent::DelegationCanceled {
                        revision,
                        delegation_id,
                        canceled_at,
                        reason,
                    },
                );
                if let Some(delta) = parent_card_delta {
                    self.publish_parent_delegation_card_delta(&inner, revision, delta);
                }
            }
        }
    }

    pub(crate) fn publish_parent_delegation_card_delta(
        &self,
        inner: &StateInner,
        revision: u64,
        delta: ParentDelegationCardDelta,
    ) {
        match delta {
            ParentDelegationCardDelta::Created {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageCreated {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    message,
                    preview,
                    status,
                    session_queue: None,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
            ParentDelegationCardDelta::Updated {
                session_id,
                message_id,
                message_index,
                message_count,
                agents,
                preview,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::ParallelAgentsUpdate {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    agents,
                    preview,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
        }
    }

    pub(crate) fn publish_delegation_child_transcript_delta(
        &self,
        inner: &StateInner,
        revision: u64,
        delta: DelegationChildTranscriptDelta,
    ) {
        match delta {
            DelegationChildTranscriptDelta::MessageCreated {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageCreated {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    message,
                    preview,
                    status,
                    session_queue: None,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
            DelegationChildTranscriptDelta::MessageUpdated {
                session_id,
                message_id,
                message_index,
                message_count,
                message,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            } => self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageUpdated {
                    revision,
                    session_id,
                    message_id,
                    message_index,
                    message_count,
                    message,
                    preview,
                    status,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            ),
        }
    }
}
