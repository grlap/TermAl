// The federation domain registry of this host: its federation state, the
// peers enrolled in it and the placements reserved on them. Nine children:
// - identity: host and session identity, role, membership state, the
//   federation settings, a peer's SSH endpoint and the peer snapshot, with
//   the validation rules of identities, settings, references, SSH
//   hostnames, endpoints and snapshots;
// - registry: the federation state (FederationState): this host's
//   identity, the version, the admission quarantine and store binding,
//   the peer records, the placements, the fields whose types the prompt,
//   entrypoints, mailbox and onboarding folders define, and the live
//   links, which are not persisted; a peer record's execution profile,
//   capacity, verification and liveness; the validation of the state and
//   of a peer record, and the step to the next generation;
// - mutations: the path a change to the state and to the federation
//   settings takes: applied to a copy under the state lock, validated,
//   installed, then waited on until it is durable, with the context a
//   change may guard on and the re-confirmation of a write left
//   unresolved; on that path, the application of new settings, whose
//   version fence depends on who configures, and the explicit continuity
//   reset; also the count of local sessions bound to a central;
// - membership: the transitions of one peer in the registry: enrollment,
//   an SSH host update, connection, verification and a change of
//   membership state;
// - snapshots: a peer's current snapshot as read from the registry, its
//   refresh for an unchanged transport and for a reconnect, the checks
//   that a snapshot is current and that admission is allowed, and the
//   removal of a lost link when the caller's transport basis and link
//   incarnation still match;
// - placement: the placement record and its state, the reservation and
//   reconciliation of a placement, the predicates of what a placement
//   reserves and authorizes, and the check of a session identity a peer
//   asserts;
// - requalification: the record retained on a peer so that its membership
//   and placements resume after a fresh pair proof, with its capture and
//   its finish;
// - views: the redacted JSON view of the registry, with a satellite's view
//   of its central;
// - operator: the local operator's HTTP handlers and their request bodies:
//   the registry view, a settings update and an SSH host update.
//
// The nine are private. This module re-exports by name what production
// code in the rest of termal takes from them, and under cfg(test)
// re-exports every crate-visible item of identity, registry and
// requalification, which the crate root takes for the test build.
//
// Does not own: pair authentication, link leases and the transport between
// hosts (src/federation_link/ and others of the federation_* folders and
// files in src/), or the stored image of the state and this host's stored
// identity (src/persist_federation_image.rs, src/persist_federation.rs).
//
// The state also holds prompt permissions, binding install intents,
// mailbox references, the mailbox directory and onboarding data, whose
// types come from src/federation_prompt/, src/federation_entrypoints/,
// src/federation_mailbox/ and src/federation_onboarding/. The validation
// of the state (registry) covers the first four and not the onboarding
// data. Otherwise this folder touches the five in these places. Where a
// binding install intent exists for the placement concerned: an SSH host
// update sets its configuration basis (membership), a reservation that
// replaces a mailbox-only placement removes it (placement), and the
// finish of requalification sets its execution basis and its peer
// verification basis. The capture of requalification can read the peer's
// onboarding report. The application of settings refuses a change of
// role or central while the mailbox directory is not empty (mutations).
//
// The children were the files federation_<child>.rs in src/.

mod identity;
mod membership;
mod mutations;
mod operator;
mod placement;
mod registry;
mod requalification;
mod snapshots;
mod views;

pub(crate) use self::identity::{
    FEDERATION_STALE_AUTHORITY, FederationHostIdentity, FederationMembershipState,
    FederationPeerSnapshot, FederationRole, FederationSessionIdentity, FederationSettings,
    federation_native_session_id_valid, validate_federation_reference,
};
pub(crate) use self::mutations::FederationMutationContext;
pub(crate) use self::operator::{
    get_federation, update_federation_settings, update_federation_ssh_host_route,
};
pub(crate) use self::placement::{
    FederationPlacement, FederationPlacementState, federation_mailbox_placement_authority,
    federation_placement_authority, federation_placement_reserves_capacity,
};
pub(crate) use self::registry::{
    FEDERATION_PROFILE_SCHEMA_VERSION, FederationExecutionProfile, FederationPeerRecord,
    FederationQuarantineReason, FederationState, FederationVerificationChecks,
    federation_next_generation,
};
pub(crate) use self::requalification::federation_requalification_finish;
pub(crate) use self::snapshots::federation_snapshot_locked;

#[cfg(test)]
pub(crate) use self::{identity::*, registry::*, requalification::*};
