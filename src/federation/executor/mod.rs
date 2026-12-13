// Executor operations between hosts. Central places a wake for a session
// on another host as one durable operation; the receiving host records it,
// associates it with its own native queue and reports what became of it.
//
// One child per responsibility:
// - protocol: the bounded application wake envelopes;
// - schema: the coordination storage for executor ownership and evidence;
// - journal: the durable operation storage;
// - mirrors: central's ownership receipts for operations another host owns;
// - reservations: the process-local scan cache over stored obligations;
// - drain: central's dispatch, one bounded operation at a time;
// - outcomes: the remote wake outcome central learns from the receiver;
// - routes: the authenticated durable-receive endpoint;
// - lifecycle: the boot-local stopping fence and outstanding receive work;
// - activation: the same-boot work after a receive;
// - authority: the receiver's commit and effect guards over a placement;
// - delivery: the association of a received operation with a native queue;
// - effects: the journal write-ahead and runtime receipt propagation;
// - recovery: the bounded local inbox recovery;
// - operation_view: one read-only view of a received operation;
// - observation: the local operator HTTP contract for one operation.
//
// Does not own: the links, enrollment and transport between hosts (other
// folders in src/federation/, among them src/federation/link/,
// src/federation/registry/ and src/federation/runtime/) or routine mail
// between hosts (src/mailbox_relay/).
//
// The children were files in src/, named federation_executor_*.rs.

mod activation;
mod authority;
mod delivery;
mod drain;
mod effects;
mod journal;
mod lifecycle;
mod mirrors;
mod observation;
mod operation_view;
mod outcomes;
mod protocol;
mod recovery;
mod reservations;
mod routes;
mod schema;

pub(crate) use self::activation::FederationExecutorActivationWorker;
pub(crate) use self::authority::{
    federation_executor_target_locked, federation_satellite_central_current_locked,
};
pub(crate) use self::delivery::FederationExecutorLiveOwner;
pub(crate) use self::drain::{FederationExecutorWakeDrain, FederationExecutorWakeSignal};
pub(crate) use self::effects::FederationExecutorHandoffIdentity;
pub(crate) use self::journal::{FederationExecutorOperation, federation_executor_read};
pub(crate) use self::mirrors::federation_executor_reserved_prefix;
pub(crate) use self::observation::get_federation_executor_operation;
pub(crate) use self::outcomes::{
    FEDERATION_EXECUTOR_OUTCOME_ROUTE, FEDERATION_EXECUTOR_OUTCOMES_SCHEMA_SQL,
    FederationExecutorOutcomeRequest, federation_executor_outcome_routes,
};
pub(crate) use self::protocol::{
    FEDERATION_EXECUTOR_WAKE_ROUTE, FederationExecutorWake, FederationExecutorWakeRequest,
};
pub(crate) use self::recovery::{FederationExecutorRecovery, FederationExecutorSenderRecovery};
pub(crate) use self::reservations::{
    FEDERATION_EXECUTOR_RESERVATION_WINDOW, FederationExecutorReservationCache,
    FederationExecutorReservationDomain, federation_executor_reservation_domain_locked,
};
pub(crate) use self::routes::federation_executor_routes;
pub(crate) use self::schema::FEDERATION_EXECUTOR_SCHEMA_SQL;

#[cfg(test)]
pub(crate) use self::recovery::FEDERATION_SENDER_RECOVERY_SQL;
#[cfg(test)]
pub(crate) use self::{
    activation::*, authority::*, journal::*, mirrors::*, operation_view::*, outcomes::*, routes::*,
};
