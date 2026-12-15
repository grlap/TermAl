// One federated mailbox delivery, from the sender's durable intent to its
// one canonical outcome: what identifies a delivery, how the central
// admits and commits it once, how the sender retries it without sending
// twice, how an exact retained outcome is replayed, and how a sender
// prepares and sends a delivery and then asks for its status, retries
// it, cancels it or cleans it up.
//
// One child per responsibility:
// - schema: the version-3 coordination schema extension of delivery: the
//   tables of sender intents, central deduplication, wake obligations
//   and retired sender namespaces;
// - identity: the immutable delivery identity and its canonical digest;
//   the central check of a delivery against its retained outcome and the
//   retired namespaces, and its commit, which records the deduplication
//   row and the pending wake obligation; the settlement of a
//   routing-only delivery's wake obligation; and the refusal and
//   cancellation of a delivery;
// - replay: the central entry point of an exact delivery: the replay of
//   a retained outcome, the hand-over to a fresh append when none is
//   retained, and the fencing of a retired target;
// - intents: the sender's durable retry registry, from the preparation
//   of an intent to its settlement and the retirement of its owner, and
//   its aggregate admission bounds;
// - routes: the sender's side of a delivery: the negotiation of the
//   delivery capability, the resolution of the target, the preparation
//   of an intent and the sending of a prepared delivery, and the
//   sender-local routes that prepare an intent, report its status,
//   retry it exactly, cancel it and clean up a terminal payload.
//
// Does not own: the federated mailbox the delivery appends to
// (src/federation/mailbox/), the executor that wakes the recipient
// (src/federation/executor/), or the local mailbox store (src/mailboxes/).
//
// The children were files in src/, named federation_delivery_*.rs;
// identity was federation_delivery.rs.

mod identity;
mod intents;
mod replay;
mod routes;
mod schema;

pub(crate) use self::identity::{
    FederationDelivery, federation_delivery_check_central, federation_delivery_commit_central,
    federation_delivery_conflict, settle_routing_only_mailbox_delivery,
};
pub(crate) use self::replay::{FederationDeliveryTerminal, FederationDeliveryTerminalState};
pub(crate) use self::routes::{
    FederationDeliveryCapability, SendMailboxApiRequest, cancel_federation_intent_route,
    gc_federation_intent_route, get_federation_intent_route, prepare_federation_intent_route,
    retry_federation_intent_route, retry_retained_federation_intent,
};
pub(crate) use self::schema::{
    FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL, FEDERATION_MAILBOX_INTENTS_PENDING_INDEX_SCHEMA_SQL,
    FEDERATION_MAILBOX_WAKES_PENDING_INDEX_SCHEMA_SQL,
};

#[cfg(test)]
pub(crate) use self::{identity::*, intents::*, replay::*, routes::*};
