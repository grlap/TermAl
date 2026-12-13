// Native cross-host routine mail. One host is a conversation's immutable
// home and holds its messages; a session on another host reaches them
// through the authenticated relay and is woken by metadata only.
//
// One child per responsibility:
// - protocol: the identities and a conversation's immutable ownership;
// - schema: the coordination storage for relay ownership;
// - store: home-owned membership, the atomic append and wake, sender pins;
// - rpc: the authenticated native mailbox operations;
// - routes: public routine-mail routing into the native home;
// - dispatch: enrollment evidence and authority for wake promotion;
// - wakes: the durable notifications and the relay wake worker;
// - local_history: a root's committed home-local history once its peer is
//   disconnected or revoked;
// - progress: read-only relay observations;
// - errors: diagnostic reasons for relay refusals and failure records.
//
// Does not own: the local mailbox store and its HTTP handlers
// (src/mailboxes/), domain mailboxes (the federation_mailbox_*.rs files) or
// test requests carried by mail (src/mailbox_test_request/).
//
// The children were files in src/, named mailbox_relay_*.rs.

mod dispatch;
mod errors;
mod local_history;
mod progress;
mod protocol;
mod routes;
mod rpc;
mod schema;
mod store;
mod wakes;

pub(crate) use self::dispatch::{
    MailboxRelayDispatchAuthority, MailboxRelayDrainOwner, consume_mailbox_relay_hold,
    local_mailbox_head_for_relay, mailbox_fifo_authority_is_fenced, mailbox_fifo_entry_is_runnable,
    mailbox_fifo_prefix, mailbox_fifo_protected_floor, mailbox_relay_admission_held,
    mailbox_relay_peer_current_locked, relay_wake_covers_boundary,
};
pub(crate) use self::errors::{
    MailboxRelayHomeRpcFailures, MailboxRelayHomeRpcStage, MailboxRelayPhaseTrace,
    MailboxRelayWriterAdmissionRefusal, NATIVE_MAILBOX_HOME_ASSOCIATION_MISSING_CODE,
    mailbox_relay_diagnostic_metadata, mailbox_relay_refusal_body, mailbox_relay_verified_refusal,
    mailbox_relay_verified_writer_admission, mailbox_relay_writer_admission_body,
};
pub(crate) use self::progress::{MailboxRelayProgress, MailboxRelayTargetProgress};
pub(crate) use self::protocol::{
    MAILBOX_RELAY_RPC_ROUTE, MailboxRelayAppend, MailboxRelayLocator, MailboxRelayOperation,
    MailboxRelayPrincipal, MailboxRelayRequest, mailbox_relay_uuid, same_mailbox_relay_enrollment,
};
pub(crate) use self::routes::{
    MailboxRelayListing, MailboxRelayUnavailableDomain, MailboxUnavailablePriorDomain,
    UNKNOWN_NATIVE_MAILBOX_LOCATOR_CODE, unknown_native_mailbox_locator,
};
pub(crate) use self::rpc::{
    MailboxRelayRequestError, NativeMailboxRelayDescriptorError, mailbox_relay_rpc_routes,
};
pub(crate) use self::schema::{
    MAILBOX_RELAY_INTENTS_PENDING_INDEX_SCHEMA_SQL,
    MAILBOX_RELAY_NOTIFICATIONS_PENDING_INDEXES_SCHEMA_SQL, MAILBOX_RELAY_SCHEMA_SQL,
    MAILBOX_RELAY_WAKE_FORMAT_SCHEMA_SQL, initialize_mailbox_relay_schema, mailbox_relay_store_id,
    validate_mailbox_relay_records,
};
pub(crate) use self::store::{
    check_mailbox_relay_home, commit_mailbox_relay_append, relay_store_error,
};
pub(crate) use self::wakes::{
    MailboxRelayHomeWakeRefusals, MailboxRelayWakeSegment, MailboxRelayWakeWorker,
    get_mailbox_relay_wake_diagnostics,
};

#[cfg(test)]
pub(crate) use self::routes::{
    NATIVE_MAILBOX_RELAY_PEER_UNAVAILABLE, mailbox_relay_current_status_unavailable,
};
#[cfg(test)]
pub(crate) use self::{
    dispatch::*, errors::*, progress::*, protocol::*, rpc::*, store::*, wakes::*,
};
