// The federation entry points: central activates a verified satellite and
// places a mailbox on one of its sessions; the satellite serves the binding
// commands a placement sends it.
//
// One child per responsibility:
// - protocol: what the entry points share: the binding commands and their
//   replies, the install intent a placement retains, the fences persistence
//   checks, and central's checks of its authority over a peer;
// - activation: central's explicit activation of a verified satellite,
//   POST /api/federation/peers/{id}/activate;
// - placement: central's establishment and recovery of a mailbox placement,
//   POST /api/federation/peers/{id}/placements;
// - binding: the satellite's pair-authenticated PREPARE and INSTALL
//   commands, POST /federation/v1/mailbox/binding.
//
// The four are private, and this module re-exports by name what the rest of
// termal takes from them.
//
// Does not own: the peers, their links and their enrollment
// (src/federation_registry/, src/federation_link/ and
// src/federation_runtime/), the placement records
// (src/federation_registry/placement.rs) or the mailbox binding an INSTALL
// writes (src/federation_mailbox/).
//
// The children were files in src/, named federation_entrypoints_*.rs.

mod activation;
mod binding;
mod placement;
mod protocol;

pub(crate) use self::activation::activate_federation_satellite_route;
pub(crate) use self::binding::serve_federation_binding_command;
pub(crate) use self::placement::reserve_federation_mailbox_placement_route;
pub(crate) use self::protocol::{
    FederationBindingCommand, FederationBindingInstallIntent, FederationBindingsFence,
    FederationNativeBindingFence, federation_binding_rpc_error, federation_binding_unknown_outcome,
    federation_entrypoint_peer, federation_validate_binding_install,
};

#[cfg(test)]
pub(crate) use self::protocol::*;
