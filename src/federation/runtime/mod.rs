// The federation worker: startup and reconfiguration of the per-peer workers
// and their handles, one enrolled pair's listener lifetime, its handshakes
// and health probes, and the credentials and OS boundary the worker uses.
//
// One child per responsibility, as each file's own header states it:
// - runtime: startup/reconfiguration of per-peer federation workers and
//   their handles;
// - runtime_io: the OS boundary and timing used by the federation worker;
// - peer: one enrolled pair's listener lifetime and published peer handle;
// - monitor: bounded central handshakes, health probes and exact SSH
//   cleanup;
// - recovery: bounded retry of an unresolved federation persistence image;
// - credentials: read-only resolution of enrollment references through the
//   OS secret store;
// - credential_read: one read-only credential lookup through reporting,
//   adoption or discard.
//
// The seven are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test), all
// seven whole.
//
// Does not own: enrollment (src/federation/registry/), the SSH process with
// its spawn and reap (src/federation/ssh/), which monitor holds as a child
// for one attempt, the per-pair loopback router (src/federation/rpc/) or the
// control heartbeat (src/federation/control/).
//
// The children were files in src/: federation_runtime.rs became runtime.rs,
// and the other six were named federation_<child>.rs.

mod credential_read;
mod credentials;
mod monitor;
mod peer;
mod recovery;
mod runtime;
mod runtime_io;

pub(crate) use self::runtime::{
    FederationPeerHandle, FederationPeerHandles, federation_wait_stop, start_federation_runtime,
};
pub(crate) use self::runtime_io::{FederationControlIo, FederationRuntimeIo, FederationSshChild};

#[cfg(test)]
pub(crate) use self::{
    credential_read::*, credentials::*, monitor::*, peer::*, recovery::*, runtime::*, runtime_io::*,
};
