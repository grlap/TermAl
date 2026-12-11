// The federation's central mailbox domain: the central host keeps the
// domain's mailboxes, and sessions on the other hosts take part in them
// over the authenticated links between hosts. The module owns the
// operation contract, the directory of qualified participants, the central
// execution of operations and reads, and the routes and RPC that carry
// them. A satellite keeps no mailbox data of the domain.
//
// One child per responsibility:
// - protocol: the versioned central-mailbox operation contract and limits;
// - errors: the bounded classification and correlation of mailbox errors;
// - namespace: the choice between the native and the domain namespace, and
//   the admission of binding history;
// - local_history: original native mailbox ownership, selected before
//   domain or relay routing;
// - identity: currency checks of qualified principals and alias resolution
//   that knows ambiguity;
// - alias: the domain alias grammar and the directory's discovery basis;
// - directory: explicit participant registration and current
//   qualified-identity checks;
// - bindings: the commit-fenced explicit native and satellite participant
//   bindings;
// - catalog: the bounded native catalog pages and their child index;
// - discovery: the bounded central discovery, with per-peer availability;
// - participation: automatic native-root discovery and mailbox-only
//   binding admission;
// - participation_rpc: the pair-authenticated discovery and routing-only
//   installation requests;
// - authority: commit-adjacent authorization of domain mailbox operations;
// - store: central mailbox creation by directory key and the authorized
//   read adapters;
// - operations: the central execution of typed mailbox operations;
// - reads: the process-local frozen read pages and receipt issuance;
// - wake_worker: the post-commit delivery of central-native wake
//   obligations;
// - references: the durable federation-owned mailbox locators;
// - reference_routes: local provisioning, publication and resolution of
//   those locators;
// - routes: the local agent and API facade and the authenticated
//   domain-only mailbox route;
// - rpc: the domain RPC bounds, sanitized failures and retained peer
//   lookup;
// - bridge: the classification of reserved references and the discovery
//   of domain participants.
//
// Does not own: standalone mailboxes and their transactions
// (src/mailboxes/), the relay of native mailboxes between hosts
// (src/mailbox_relay/), or the links, enrollment and transport between
// hosts (other folders in src/federation/, among them
// src/federation/link/, src/federation/registry/ and
// src/federation/runtime/).
//
// The children were files in src/, named federation_mailbox_*.rs.

mod alias;
mod authority;
mod bindings;
mod bridge;
mod catalog;
mod directory;
mod discovery;
mod errors;
mod identity;
mod local_history;
mod namespace;
mod operations;
mod participation;
mod participation_rpc;
mod protocol;
mod reads;
// Declared before the modules that use its macro; federation/mod.rs and
// main.rs pass the macro on.
#[macro_use]
mod references;
mod reference_routes;
mod routes;
mod rpc;
mod store;
mod wake_worker;

pub(crate) use self::alias::{
    FederationMailboxAlias, FederationMailboxAliasBasis, federation_mailbox_alias_row,
    select_federation_mailbox_alias,
};
pub(crate) use self::authority::{FederationMailboxAdmission, FederationMailboxAuthority};
pub(crate) use self::bridge::{
    mailbox_peer_session_listing, mailbox_reference_handle,
    resolve_domain_mailbox_reference_with_basis,
};
pub(crate) use self::catalog::FederationCatalogChildren;
pub(crate) use self::errors::{
    federation_mailbox_unknown_response, federation_mailbox_verified_error,
};
pub(crate) use self::identity::{
    federation_mailbox_central_checked, federation_mailbox_participant_current_locked,
    federation_mailbox_remote_in_domain, resolve_federation_mailbox_participant_locked,
};
pub(crate) use self::local_history::{
    NATIVE_MAILBOX_ROUTE_MISS_LIMIT, NativeMailboxRouteMiss, OriginalMailboxLookup,
};
pub(crate) use self::namespace::{
    NativeMailboxNamespace, native_mailbox_local_target_error, native_sender_has_domain_intent,
    native_sender_has_relay_intent, refuse_standalone_mailbox_history,
    require_domain_mailbox_target,
};
pub(crate) use self::operations::federation_mailbox_response;
pub(crate) use self::participation::{
    FederationParticipationCommand, federation_directory_alias_available,
    federation_participation_qualified,
};
pub(crate) use self::participation_rpc::serve_federation_participation;
pub(crate) use self::protocol::{
    FEDERATION_MAILBOX_REQUEST_BYTES, FEDERATION_MAILBOX_RESPONSE_BYTES,
    FEDERATION_MAILBOX_SCHEMA_VERSION, FEDERATION_MAILBOX_WIRE_VERSION, FederationMailboxBinding,
    FederationMailboxOperation, FederationMailboxParticipant, FederationMailboxProtocol,
    FederationMailboxRequest, FederationMailboxResponse, federation_mailbox_display_name,
    federation_mailbox_root_locked, new_federation_native_creation_id,
};
pub(crate) use self::reads::{FederationMailboxClientRead, FederationMailboxReadCache};
pub(crate) use self::reference_routes::{
    list_federation_mailbox_references, provision_federation_mailbox_reference,
    resolve_federation_mailbox_reference,
};
pub(crate) use self::references::{
    FederationMailboxReference, FederationReferenceContext, federation_reference_settled_locked,
};
pub(crate) use self::routes::{
    federation_mailbox_routes, get_or_create_federation_mailbox, join_federation_mailboxes,
    list_federation_mailbox_directory_with_query, list_federation_mailbox_participants_with_basis,
    negotiate_federation_mailboxes,
};
pub(crate) use self::rpc::{
    FEDERATION_MAILBOX_UNKNOWN_OUTCOME, federation_mailbox_unknown_outcome,
};
pub(crate) use self::wake_worker::FederationMailboxWakeWorker;

#[cfg(test)]
pub(crate) use self::references::*;
#[cfg(test)]
pub(crate) use self::{
    alias::*, bridge::*, catalog::*, participation::*, protocol::*, reads::*, routes::*, rpc::*,
};
