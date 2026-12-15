// Authentication of the federation link between two hosts: the attestation
// handshake, the security context of a link incarnation and the MAC on
// HTTP requests and replies, with the framing and primitives under them.
//
// One child per responsibility, as each file's own header states it:
// - crypto: canonical bounded TLV framing, OS randomness and RustCrypto
//   operations;
// - context: per-incarnation keys, replay reservation and bounded sender
//   allocation;
// - install: cancellation-independent durable context installation and
//   exact teardown;
// - attestation: peer proof transcripts and mutual key confirmation on
//   owned streams;
// - attestation_budget: separate SSH startup, peer-proof and local-install
//   classifications;
// - http_mac: exact request/response representations and strict
//   MAC-header parsing;
// - http_authenticate: MAC-first request admission and authenticated
//   responses/refusals;
// - rpc_authenticated: bounded sender counters and MAC-verified
//   machine-to-machine replies.
//
// The eight are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test),
// attestation, attestation_budget, context, crypto, http_authenticate and
// http_mac whole.
//
// Does not own: enrollment and membership (src/federation/registry/) or
// the SSH child (src/federation/ssh/process.rs).
//
// The children were files in src/: federation_security_context.rs and
// federation_security_install.rs became context.rs and install.rs, and
// the other six were named federation_<child>.rs.

mod attestation;
mod attestation_budget;
mod context;
mod crypto;
mod http_authenticate;
mod http_mac;
mod install;
mod rpc_authenticated;

pub(crate) use self::attestation::federation_attest_satellite;
pub(crate) use self::attestation_budget::{
    FEDERATION_ATTEST_TIMEOUT, FEDERATION_LINK_STARTUP_TIMEOUT, federation_attest_central_started,
    federation_attestation_error, federation_timeout_from_env,
};
pub(crate) use self::context::FederationSecurityContext;
pub(crate) use self::crypto::{
    FEDERATION_CONTROL_PREFACE, FEDERATION_FRAME_LIMIT, FEDERATION_MAC_HEADER,
    FederationControlFrameFailure, federation_auth_refused, federation_control_io_kind,
    federation_control_read_frame, federation_control_write_frame, federation_decode,
    federation_encode, federation_mac, federation_random, federation_verify_mac,
};
pub(crate) use self::http_authenticate::federation_authenticate_message;
pub(crate) use self::install::FederationControlGuard;
pub(crate) use self::rpc_authenticated::FederationRpcRequestError;

#[cfg(test)]
pub(crate) use self::{
    attestation::*, attestation_budget::*, context::*, crypto::*, http_authenticate::*, http_mac::*,
};
