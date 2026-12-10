// Machine-to-machine federation HTTP: the bounded client, the per-pair
// loopback router, the dedicated listener's connections and the wire
// envelopes.
//
// One child per responsibility, as each file's own header states it:
// - rpc: bounded machine-to-machine federation HTTP;
// - listener: the per-pair loopback router and authenticated caller
//   context;
// - listener_control: bounded control/HTTP preface discrimination on the
//   dedicated listener;
// - listener_io: bounded accepted connections and shutdown cancellation of
//   their IO;
// - protocol: federation wire envelopes and their asserted-identity
//   comparisons;
// - native_binding_proof: authenticated read-only proof of an already
//   installed native binding.
//
// The six are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test),
// listener, listener_io and protocol whole.
//
// Does not own: the MAC on requests and replies (src/federation_security/)
// or the link and its lease (src/federation_link/link.rs).
//
// The children were files in src/: federation_rpc.rs became rpc.rs, and
// the other five were named federation_<child>.rs.

mod listener;
mod listener_control;
mod listener_io;
mod native_binding_proof;
mod protocol;
mod rpc;

pub(crate) use self::listener::{
    FederationAuthenticatedPeer, FederationAuthorityCheck, FederationListenerState,
    federation_router,
};
pub(crate) use self::listener_control::serve_federation_control_listener;
pub(crate) use self::native_binding_proof::{
    FederationNativeBindingProof, FederationNativeBindingRequest,
};
pub(crate) use self::protocol::FederationRequestAuthority;
pub(crate) use self::rpc::{
    FederationRpcClient, FederationRpcRoute, federation_transport_unavailable,
};

#[cfg(test)]
pub(crate) use self::{listener::*, listener_io::*, protocol::*};
