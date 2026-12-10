// The link between two enrolled hosts: the pair capability and
// link-incarnation leases, the worker transport basis, and per-peer RPC
// pressure and reconnect delay.
//
// One child per responsibility, as each file's own header states it:
// - link: the pair capability and link-incarnation leases;
// - basis: the worker transport basis and cancellation-independent
//   settlement lifetime;
// - bounds: per-peer RPC pressure and reconnect delay;
// - channel_authority: M1 transport-basis validation and exact retirement
//   of the recorded link incarnation; its post-commit link registration is
//   compiled for tests only.
//
// The four are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test), bounds
// and link whole. channel_authority adds methods to FederationChannel and
// declares no item of its own.
//
// Does not own: enrollment and membership (src/federation_registry/), peer
// proofs and mutual key confirmation (src/federation_security/attestation.rs)
// or the SSH child (src/federation_ssh/).
//
// The children were files in src/: federation_link.rs became link.rs, and
// the other three were named federation_<child>.rs.

mod basis;
mod bounds;
mod channel_authority;
mod link;

pub(crate) use self::basis::{FederationBasisSettlement, FederationTransportBasis};
pub(crate) use self::bounds::FederationBackoff;
pub(crate) use self::link::{
    FEDERATION_AUTHORITY_HEADER, FEDERATION_INCARNATION_HEADER, FEDERATION_PROTOCOL_VERSION,
    FederationChannel, FederationLinkLease, FederationLinkState, FederationPairCapability,
    federation_stale_link,
};

#[cfg(test)]
pub(crate) use self::{bounds::*, link::*};
