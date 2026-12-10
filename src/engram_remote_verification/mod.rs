// Remote verification through Engram. Two children:
// - wire: the request and the receipt of Engram's remote-verification
//   contract, and their checks;
// - delivery: the settlement of a causal test completion, which sends that
//   request, and the recovery worker that settles the ready completions.
//
// wire was src/engram_remote_verification.rs and delivery
// src/engram_causal_completion_delivery.rs.

mod delivery;
mod wire;

pub(crate) use self::delivery::CausalTestCompletionRecovery;
pub(crate) use self::wire::{Association, IntendedUse, Purpose, Request};

#[cfg(test)]
pub(crate) use self::wire::Reason;
