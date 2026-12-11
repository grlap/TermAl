// The session obligation ledger: passive historical records that the
// persisted state carries. Two children:
// - ledger: the ledger, with its version and its bounds, the obligation
//   entries it holds, the unsettled control image that the frozen request
//   of a checkpoint-containment entry can be, and the checks of their
//   stored shapes and identities;
// - checkpoint: the checkpoint operations the ledger holds beside its
//   entries (an original checkpoint, its progress, its attempts and the
//   obligation entry that protects it) and their validation.
//
// ledger was src/engram_session_obligations.rs and checkpoint
// src/engram_containment_checkpoint.rs.

mod checkpoint;
mod ledger;

pub(crate) use self::checkpoint::{EngramCheckpointAttemptResult, EngramCheckpointOperation};
pub(crate) use self::ledger::{
    ENGRAM_SESSION_OBLIGATION_MAX_BYTES, EngramSessionObligationLedger, EngramUnsettledControlImage,
};

#[cfg(test)]
pub(crate) use self::{checkpoint::*, ledger::*};
