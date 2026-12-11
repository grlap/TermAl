// The SSH child of the federation transport: its arguments, the process,
// its control stream, its diagnostics and its outstanding operations.
//
// One child per responsibility, as each file's own header states it:
// - ssh: federation-only SSH argv;
// - process: a single federation SSH child and reap-before-replace
//   cleanup;
// - stdio_control: bounded stdio-to-async buffering for the one owned SSH
//   control stream;
// - diagnostics: bounded SSH stderr classification and exit observations
//   for the owned child;
// - settlement: retains an exact outstanding SSH operation and any child
//   needing another reap.
//
// The five are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test),
// diagnostics, ssh and stdio_control whole.
//
// Does not own: the validation of a remote connection's configuration,
// which ssh.rs takes from src/remote/ssh.rs, or the spawn of the SSH
// command, which process.rs takes from there.
//
// The children were files in src/: federation_ssh.rs (ssh),
// federation_ssh_diagnostics.rs (diagnostics), federation_ssh_settlement.rs
// (settlement), federation_process.rs and federation_stdio_control.rs.

mod diagnostics;
mod process;
mod settlement;
mod ssh;
mod stdio_control;

pub(crate) use self::diagnostics::FederationSshDiagnostics;
pub(crate) use self::process::{FederationSshProcess, start_federation_ssh};
pub(crate) use self::settlement::{
    FederationOsAccount, federation_os_cleanup, federation_os_operation,
};

#[cfg(test)]
pub(crate) use self::{diagnostics::*, ssh::*, stdio_control::*};
