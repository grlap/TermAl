// Engram's control process: the persistent `engram control` child TermAl
// keeps per session, and what a failed call on it lets the host report.
//
// One child per responsibility:
// - transport: the cached control child per session, its worker thread,
//   startup handshake and idle lifecycle, and the JSON-lines frame exchange;
// - stderr: the bounded capture of the control child's stderr, of which
//   only a fixed class and scalar metadata leave it;
// - non_application: whether the reply to a failed invocation certifies
//   that the producer applied nothing.
//
// The three are private, and this module re-exports by name what the rest
// of termal takes from them.
//
// Does not own: the EngramControlTransport trait, the protocol types and
// EngramTransportError (src/engram_host_adapter/work_session.rs), or the retry and
// dispatch policy over a failure.
//
// The children were files in src/, named engram_control_*.rs.
// src/engram_control_mode.rs keeps its place: despite its name it is the
// ordinary queue's selection and Resume, not part of the control process.

mod non_application;
mod stderr;
mod transport;

pub(crate) use self::non_application::EngramInvocationApplication;
pub(crate) use self::transport::{EngramControlProcessEvidence, ProcessEngramControlTransport};

#[cfg(test)]
pub(crate) use self::transport::*;
